//! The local queue of claimed numbers between listing chunks and the
//! factoring threads.
//!
//! A chunk from `list_by_type` arrives with each number's id and value, so a
//! number costs no request of its own before it is factored. Each is claimed
//! in the results database as it is queued, which keeps other workers on the
//! same database off it; the claim is renewed when the number leaves the
//! queue, since cleanup treats an old claim as a dead worker's. This module
//! makes no requests: the pipeline fetches and hands it the data, which keeps
//! it testable.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use anyhow::Result;
use num_bigint::BigUint;

use crate::client::Listed;
use crate::db::{Claim, Db, NewNumber};
use crate::pipeline::{decimal, label, Job};

/// Numbers that have waited longer than this are checked again before they
/// are factored: others work the same lists, and a listing is stale within
/// minutes. Younger ones rely on the report's response instead, which says
/// if the number was already factored.
pub const FRESH_FOR: Duration = Duration::from_secs(10 * 60);

/// At most this many numbers are checked in one batched request.
pub const RECHECK_LIMIT: usize = 100;

struct Queued {
    id: u64,
    n: BigUint,
    term: String,
    digits: u32,
    /// When the claim was made or last renewed, as stored in the database.
    claimed_ms: u64,
    /// When the number was listed, or last checked to still be composite.
    seen: Instant,
}

/// What became of one chunk.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Admitted {
    pub queued: usize,
    /// Already queued here, or claimed by another worker on this database.
    pub claimed_elsewhere: usize,
    /// Given up on before, or flagged.
    pub tried: usize,
    /// Lines naming each number whose value was not plain decimal.
    pub bad_terms: Vec<String>,
}

pub struct WorkQueue {
    queue: VecDeque<Queued>,
    ids: HashSet<u64>,
    engine: &'static str,
    timeout_secs: u64,
}

impl WorkQueue {
    pub fn new(engine: &'static str, timeout_secs: u64) -> Self {
        Self { queue: VecDeque::new(), ids: HashSet::new(), engine, timeout_secs }
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Whether to fetch the next chunk: under a quarter of one is left, so the
    /// factoring threads never wait on a download.
    pub fn needs_refill(&self, chunk: u32) -> bool {
        self.queue.len() < (chunk as usize / 4).max(1)
    }

    /// Claims and queues a chunk's numbers. `busy` holds ids the factoring
    /// threads have now, which are not queued again.
    pub fn admit(&mut self, db: &mut Db, rows: Vec<Listed>, busy: &HashSet<u64>, now: Instant, now_ms: u64) -> Result<Admitted> {
        let mut out = Admitted::default();
        for row in rows {
            // For C numbers the value is in `preview`; `term` is empty.
            let term = if row.term.is_empty() { row.preview } else { row.term };
            let digits = row.digits as u32;
            // Parsed before claiming, so a bad term leaves no database row.
            let Some(n) = decimal(&term) else {
                out.bad_terms.push(format!("skip  {}: not a decimal term", label(&term, digits, row.fid)));
                continue;
            };
            if self.ids.contains(&row.fid) || busy.contains(&row.fid) {
                out.claimed_elsewhere += 1;
                continue;
            }
            let new = NewNumber { id: row.fid, number: &term, digits, engine: self.engine, timeout_secs: self.timeout_secs };
            match db.claim(&new, true, now_ms)? {
                Claim::Claimed => {
                    self.ids.insert(row.fid);
                    self.queue.push_back(Queued { id: row.fid, n, term, digits, claimed_ms: now_ms, seen: now });
                    out.queued += 1;
                }
                Claim::Running => out.claimed_elsewhere += 1,
                Claim::Tried(_) => out.tried += 1,
            }
        }
        Ok(out)
    }

    /// Queued numbers last seen as composite more than [`FRESH_FOR`] ago, at
    /// most [`RECHECK_LIMIT`] of them, to check in one request.
    pub fn due_for_recheck(&self, now: Instant) -> Vec<u64> {
        self.queue
            .iter()
            .filter(|q| now.duration_since(q.seen) > FRESH_FOR)
            .take(RECHECK_LIMIT)
            .map(|q| q.id)
            .collect()
    }

    /// Applies a recheck: numbers no longer status C leave the queue and
    /// their claims are released; the rest count as fresh again. A number
    /// whose check failed stays, and its report will tell. Returns how many
    /// were dropped.
    pub fn apply_recheck(&mut self, db: &mut Db, results: Vec<(u64, Result<String>)>, now: Instant, now_ms: u64) -> Result<usize> {
        let mut gone = Vec::new();
        for (id, status) in results {
            match status {
                Ok(status) if status != "C" => gone.push(id),
                _ => {
                    if let Some(q) = self.queue.iter_mut().find(|q| q.id == id) {
                        q.seen = now;
                    }
                }
            }
        }
        self.queue.retain(|q| !gone.contains(&q.id));
        for id in &gone {
            self.ids.remove(id);
        }
        db.cancel(gone.iter().copied(), now_ms)?;
        Ok(gone.len())
    }

    /// The next number to factor, its claim renewed. `Ok(None)` means the
    /// front number was skipped: its claim lapsed while it waited and another
    /// worker took it, or the queue is empty.
    pub fn take(&mut self, db: &mut Db, now_ms: u64) -> Result<Option<Job>> {
        let Some(q) = self.queue.pop_front() else { return Ok(None) };
        self.ids.remove(&q.id);
        if !db.renew(q.id, q.claimed_ms, now_ms)? {
            // Cancelled as stale. Claim it again unless another worker has.
            let new = NewNumber { id: q.id, number: &q.term, digits: q.digits, engine: self.engine, timeout_secs: self.timeout_secs };
            if db.claim(&new, true, now_ms)? != Claim::Claimed {
                println!("skip  {}: another worker took it while it was queued here", label(&q.term, q.digits, q.id));
                return Ok(None);
            }
        }
        Ok(Some(Job { id: q.id, n: q.n, term: q.term, digits: q.digits }))
    }

    /// Every queued id, emptying the queue, so the claims can be released.
    pub fn drain_ids(&mut self) -> Vec<u64> {
        self.ids.clear();
        self.queue.drain(..).map(|q| q.id).collect()
    }
}

/// An offset into a pool of `pool` numbers from which a chunk of `chunk`
/// still fits, picked at random: every client listing from offset 0 would
/// get the same numbers, and others work the head of the list too.
pub fn random_offset(pool: u64, chunk: u32, seed: u64) -> u64 {
    let room = pool.saturating_sub(u64::from(chunk));
    if room == 0 {
        return 0;
    }
    // splitmix64, enough to spread workers apart.
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (z ^ (z >> 31)) % (room + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Factor, Finished, Status};

    fn temp_db(name: &str) -> Db {
        let dir = std::env::temp_dir().join(format!("factordb-queue-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Db::open(&dir.join("test.sqlite"), 10_000_000).unwrap()
    }

    fn row(fid: u64, value: &str) -> Listed {
        Listed { fid, digits: value.chars().count() as u64, term: String::new(), preview: value.to_string() }
    }

    fn rows(ids: std::ops::Range<u64>) -> Vec<Listed> {
        ids.map(|i| row(i, &(1_000_000_007 * i).to_string())).collect()
    }

    #[test]
    fn refills_when_under_a_quarter_of_a_chunk_is_left() {
        let mut db = temp_db("refill");
        let mut queue = WorkQueue::new("hybrid", 60);
        let now = Instant::now();
        assert!(queue.needs_refill(200));
        let admitted = queue.admit(&mut db, rows(1..201), &HashSet::new(), now, 1).unwrap();
        assert_eq!(admitted.queued, 200);
        assert!(!queue.needs_refill(200));
        // Take 150: 50 left, which is not under a quarter of 200 yet.
        for _ in 0..150 {
            assert!(queue.take(&mut db, 2).unwrap().is_some());
        }
        assert!(!queue.needs_refill(200));
        queue.take(&mut db, 2).unwrap();
        assert!(queue.needs_refill(200));
        // The next chunk joins the end; the queue keeps its order.
        queue.admit(&mut db, rows(201..401), &HashSet::new(), now, 3).unwrap();
        assert_eq!(queue.len(), 249);
        assert_eq!(queue.take(&mut db, 4).unwrap().unwrap().id, 152);
    }

    #[test]
    fn a_claimed_number_is_not_handed_to_a_second_worker() {
        let mut db = temp_db("second");
        let (mut a, mut b) = (WorkQueue::new("hybrid", 60), WorkQueue::new("hybrid", 60));
        let now = Instant::now();
        assert_eq!(a.admit(&mut db, rows(1..4), &HashSet::new(), now, 1).unwrap().queued, 3);
        // Worker B lists the same chunk from the same database: nothing for it.
        let admitted = b.admit(&mut db, rows(1..4), &HashSet::new(), now, 2).unwrap();
        assert_eq!((admitted.queued, admitted.claimed_elsewhere), (0, 3));
        // A's own repeat listing, or ids its threads hold, are not queued twice.
        let busy: HashSet<u64> = [5].into();
        let admitted = a.admit(&mut db, rows(1..6), &busy, now, 3).unwrap();
        assert_eq!((admitted.queued, admitted.claimed_elsewhere), (1, 4));

        // A's claim on 1 lapses while queued, and B claims it: A skips it.
        db.cleanup(10_000, Duration::from_secs(3600), Duration::from_millis(100)).unwrap();
        assert_eq!(b.admit(&mut db, rows(1..2), &HashSet::new(), now, 10_000).unwrap().queued, 1);
        assert!(a.take(&mut db, 10_001).unwrap().is_none());
        // A lapsed claim nobody else took is simply claimed again.
        assert_eq!(a.take(&mut db, 10_002).unwrap().unwrap().id, 2);
    }

    #[test]
    fn a_stale_queued_number_is_skipped() {
        let mut db = temp_db("stale");
        let mut queue = WorkQueue::new("hybrid", 60);
        let listed = Instant::now();
        queue.admit(&mut db, rows(1..4), &HashSet::new(), listed, 1).unwrap();
        assert!(queue.due_for_recheck(listed + Duration::from_secs(60)).is_empty());

        let later = listed + FRESH_FOR + Duration::from_secs(1);
        let due = queue.due_for_recheck(later);
        assert_eq!(due, [1, 2, 3]);
        // 2 was factored elsewhere meanwhile; 3's check failed, so it stays.
        let results = vec![(1, Ok("C".to_string())), (2, Ok("FF".to_string())), (3, Err(anyhow::anyhow!("timeout")))];
        assert_eq!(queue.apply_recheck(&mut db, results, later, 2).unwrap(), 1);
        assert!(queue.due_for_recheck(later).is_empty(), "checked numbers count as fresh again");
        let ids: Vec<u64> = std::iter::from_fn(|| queue.take(&mut db, 3).unwrap()).map(|j| j.id).collect();
        assert_eq!(ids, [1, 3]);
        // 2's claim was released, so another worker may take it later.
        let mut other = WorkQueue::new("hybrid", 60);
        assert_eq!(other.admit(&mut db, rows(2..3), &HashSet::new(), later, 4).unwrap().queued, 1);
    }

    #[test]
    fn a_non_decimal_term_is_skipped_without_a_claim() {
        let mut db = temp_db("bad");
        let mut queue = WorkQueue::new("hybrid", 60);
        let chunk = vec![row(1, "123456789012345678901"), row(2, "12345678901234567890x"), row(3, "")];
        let admitted = queue.admit(&mut db, chunk, &HashSet::new(), Instant::now(), 1).unwrap();
        assert_eq!(admitted.queued, 1);
        assert_eq!(admitted.bad_terms.len(), 2);
        assert!(admitted.bad_terms[0].contains("id 2") && admitted.bad_terms[0].ends_with("not a decimal term"));
        // No row was claimed for them: a fixed term can still be queued.
        assert_eq!(queue.admit(&mut db, vec![row(2, "12345678901234567890")], &HashSet::new(), Instant::now(), 2).unwrap().queued, 1);
    }

    #[test]
    fn tried_numbers_are_not_queued_again() {
        let mut db = temp_db("tried");
        let mut queue = WorkQueue::new("hybrid", 60);
        queue.admit(&mut db, rows(1..2), &HashSet::new(), Instant::now(), 1).unwrap();
        let job = queue.take(&mut db, 2).unwrap().unwrap();
        let none: [Factor; 0] = [];
        db.record(job.id, &Finished { status: Status::NoFactor, factors: &none, seconds: 60.0, cross_check: None }, 3).unwrap();
        assert_eq!(queue.admit(&mut db, rows(1..2), &HashSet::new(), Instant::now(), 4).unwrap().tried, 1);
    }

    #[test]
    fn offsets_leave_room_for_a_whole_chunk() {
        assert_eq!(random_offset(150, 200, 7), 0);
        assert_eq!(random_offset(200, 200, 7), 0);
        let offsets: HashSet<u64> = (0..200).map(|seed| random_offset(599, 200, seed)).collect();
        assert!(offsets.iter().all(|&o| o <= 399));
        assert!(offsets.len() > 50, "offsets should spread out, got {}", offsets.len());
    }
}
