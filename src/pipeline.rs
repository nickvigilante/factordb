//! One thread talks to factordb; the others only factor.
//!
//! factordb's rate limit is per address, so every request goes through the
//! single API thread that owns the [`Client`]: requests can never overlap, and
//! a 429 stops the whole run in one place. Factoring threads block on a bounded
//! queue and send what they find back on a second channel, which the API
//! thread drains between requests.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossbeam_channel::{bounded, unbounded, Receiver, RecvTimeoutError, Sender, TrySendError};
use num_bigint::BigUint;

use crate::client::{Client, QuotaStop};
use crate::db::{Claim, Db, Factor, Finished, NewNumber, Status};
use crate::ecm::Factorization;
use crate::queue::{self, WorkQueue};
use crate::state::{CrossCheck, Verdict};

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Factors a number as far as it can before the deadline.
pub type Engine = Arc<dyn Fn(&BigUint, Instant) -> Result<Found> + Send + Sync>;

/// What an engine found, and its cross-check if this number was sampled.
pub struct Found {
    pub factorization: Factorization,
    pub check: Option<CrossCheck>,
}

/// How long the API thread waits on a result while the queue is full, before
/// checking again whether there is room.
const FULL_QUEUE_WAIT: Duration = Duration::from_millis(500);

/// How often a long run deletes old rows and checks the database size.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(10 * 60);

pub struct Settings {
    pub threads: usize,
    pub timeout_secs: u64,
    pub digits_min: u32,
    pub digits_max: u32,
    /// Numbers per listing chunk.
    pub batch: u32,
    /// Reports per request, at most.
    pub report_batch: usize,
    pub max_quota: f64,
    /// At `max_quota`, wait for the budgets to reset instead of stopping.
    pub wait_for_quota: bool,
    pub dry_run: bool,
    /// Recorded with each result, so a number one engine gave up on is still
    /// tried by another.
    pub engine_name: &'static str,
    /// How long submitted and cancelled numbers stay in the database.
    pub retain: Duration,
}

impl Settings {
    /// Age after which a queued claim must belong to a worker that died: a
    /// number waits at most one turn in the queue, then runs for at most its
    /// timeout plus a cross-check of the same length.
    fn stale_after(&self) -> Duration {
        Duration::from_secs(4 * self.timeout_secs + 60)
    }
}

pub enum Source {
    One(String),
    Random { limit: Option<u64> },
}

pub(crate) struct Job {
    pub(crate) id: u64,
    pub(crate) n: BigUint,
    pub(crate) term: String,
    pub(crate) digits: u32,
}

/// A factored number waiting to be reported with others in one request.
struct Pending {
    job: Job,
    factors: Vec<String>,
    fully: bool,
    millis: u64,
}

/// Reports are sent at least this often, however few are waiting, so a slow
/// size (70 digits, a result every few seconds) still reports promptly.
const REPORT_EVERY: Duration = Duration::from_secs(5);

/// How often the quota is checked while numbers are being factored, besides
/// before each chunk. `quota_status` is exempt from the quota, and at about
/// 150 reports a minute the processing-time budget fills in under half an
/// hour, so a check per chunk could overshoot `--max-quota`.
const QUOTA_EVERY: Duration = Duration::from_secs(15);

struct Done {
    job: Job,
    result: Result<Found>,
    seconds: f64,
}

pub struct Pipeline {
    client: Client,
    db: Db,
    settings: Settings,
    in_flight: HashSet<u64>,
    last_cleanup: Instant,
    queue: WorkQueue,
    pending: Vec<Pending>,
    last_report: Instant,
    last_quota: Instant,
    /// Status-C numbers per digit size, for picking chunk offsets; refetched
    /// at each cleanup, as the pools shrink.
    pool_sizes: Option<BTreeMap<u32, u64>>,
}

impl Pipeline {
    pub fn new(client: Client, db: Db, settings: Settings) -> Result<Self> {
        let queue = WorkQueue::new(settings.engine_name, settings.timeout_secs);
        let mut pipeline = Self {
            client,
            db,
            settings,
            in_flight: HashSet::new(),
            last_cleanup: Instant::now(),
            queue,
            pending: Vec::new(),
            last_report: Instant::now(),
            last_quota: Instant::now(),
            pool_sizes: None,
        };
        pipeline.cleanup()?;
        Ok(pipeline)
    }

    fn cleanup(&mut self) -> Result<()> {
        self.last_cleanup = Instant::now();
        self.pool_sizes = None;
        let report = self.db.cleanup(now_ms(), self.settings.retain, self.settings.stale_after())?;
        if report.stale + report.expired + report.trimmed > 0 {
            eprintln!(
                "database: removed {} old rows{}, released {} stale claims; {:.1} MB in use",
                report.expired + report.trimmed,
                if report.trimmed > 0 { format!(" ({} early, to stay under the size limit)", report.trimmed) } else { String::new() },
                report.stale,
                report.bytes as f64 / 1e6
            );
        }
        if let Some(summary) = self.client.usage_summary() {
            eprintln!("{summary}");
        }
        Ok(())
    }

    pub fn run(mut self, source: Source, engine: Engine) -> Result<()> {
        let threads = self.settings.threads.max(1);
        let timeout = Duration::from_secs(self.settings.timeout_secs);
        // Room for one waiting job per thread keeps every thread busy without
        // holding numbers that may be factored by someone else in the meantime.
        let (work_tx, work_rx) = bounded::<Job>(threads);
        let (done_tx, done_rx) = unbounded::<Done>();

        let handles: Vec<_> = (0..threads)
            .map(|i| {
                let work_rx = work_rx.clone();
                let done_tx = done_tx.clone();
                let engine = Arc::clone(&engine);
                thread::Builder::new()
                    .name(format!("factor-{i}"))
                    .spawn(move || {
                        for job in work_rx {
                            let start = Instant::now();
                            let result = engine(&job.n, start + timeout);
                            let seconds = start.elapsed().as_secs_f64();
                            if done_tx.send(Done { job, result, seconds }).is_err() {
                                break;
                            }
                        }
                    })
                    .expect("spawning a thread")
            })
            .collect();
        drop(work_rx);
        drop(done_tx);

        let fed = self.feed(source, &work_tx, &done_rx);
        // Closing the queue lets each thread exit after its current number.
        drop(work_tx);
        let drained = match fed {
            Ok(()) => done_rx.iter().try_for_each(|done| self.finish(done)).and_then(|()| self.flush_reports()),
            // A quota stop leaves room under the budget's cap, so the reports
            // waiting are sent rather than left for `resubmit`, which the
            // homelab never runs. After a 429 or another error they stay in
            // the database as `factored`: sending now would only draw
            // another 429.
            Err(e) => {
                if e.is::<QuotaStop>()
                    && let Err(flush) = self.flush_reports()
                {
                    eprintln!("warning: could not send the waiting reports: {flush:#}");
                }
                if !self.in_flight.is_empty() {
                    eprintln!("waiting for {} running numbers to stop", self.in_flight.len());
                }
                Err(e)
            }
        };
        for handle in handles {
            let _ = handle.join();
        }
        // Numbers whose results were never processed, and those still queued,
        // go back to the pool.
        let mut ids: Vec<u64> = self.in_flight.drain().collect();
        ids.extend(self.queue.drain_ids());
        if !ids.is_empty()
            && let Err(e) = self.db.cancel(ids, now_ms())
        {
            eprintln!("warning: could not release unfinished claims: {e:#}");
        }
        if let Some(summary) = self.client.usage_summary() {
            eprintln!("{summary}");
        }
        drained
    }

    fn feed(&mut self, source: Source, work_tx: &Sender<Job>, done_rx: &Receiver<Done>) -> Result<()> {
        match source {
            Source::One(expr) => {
                if let Some(job) = self.prepare(&expr, false)? {
                    self.dispatch(job, work_tx, done_rx)?;
                }
                Ok(())
            }
            Source::Random { limit } => self.feed_random(limit, work_tx, done_rx),
        }
    }

    /// Lists composites in chunks, queues them, and keeps the factoring
    /// threads fed from the queue, refilling it before it runs dry.
    fn feed_random(&mut self, limit: Option<u64>, work_tx: &Sender<Job>, done_rx: &Receiver<Done>) -> Result<()> {
        let mut digits = self.settings.digits_min;
        let mut dispatched = 0;
        // Set once the top size yields nothing new; the queue then runs down.
        let mut exhausted = false;
        loop {
            if limit.is_some_and(|limit| dispatched >= limit) {
                return Ok(());
            }
            self.drain(done_rx)?;
            if self.last_report.elapsed() >= REPORT_EVERY {
                self.flush_reports()?;
            }
            if self.last_cleanup.elapsed() >= CLEANUP_INTERVAL {
                self.cleanup()?;
            }
            let refill = !exhausted && self.queue.needs_refill(self.settings.batch);
            if refill || self.last_quota.elapsed() >= QUOTA_EVERY {
                self.last_quota = Instant::now();
                self.check_quota(done_rx)?;
            }
            if refill {
                // A chunk with nothing new means this size is finished.
                if self.refill(digits)? == 0 {
                    if digits >= self.settings.digits_max {
                        exhausted = true;
                    } else {
                        digits += 1;
                        println!("moving on to {digits}-digit composites");
                    }
                    continue;
                }
            }
            if self.queue.len() == 0 {
                if exhausted {
                    println!("no composites of {} digits left to work on", self.digits_label());
                    return Ok(());
                }
                continue;
            }
            self.recheck_old()?;
            if let Some(job) = self.queue.take(&mut self.db, now_ms())? {
                self.dispatch(job, work_tx, done_rx)?;
                dispatched += 1;
            }
        }
    }

    /// Lists the next chunk of `digits`-digit composites and queues the new
    /// ones. Returns how many were queued.
    fn refill(&mut self, digits: u32) -> Result<usize> {
        if self.pool_sizes.is_none() {
            // Only used to spread offsets, so a failure falls back to offset 0.
            let sizes = self.client.composite_counts(self.settings.digits_min, self.settings.digits_max);
            self.pool_sizes = Some(sizes.unwrap_or_else(|e| {
                eprintln!("warning: could not count composites per size ({e:#}); listing from the start");
                BTreeMap::new()
            }));
        }
        let pool = self.pool_sizes.as_ref().and_then(|s| s.get(&digits)).copied().unwrap_or(0);
        let chunk = self.settings.batch;
        let offset = queue::random_offset(pool, chunk, now_ms() ^ u64::from(std::process::id()));
        let mut admitted = self.admit(digits, offset)?;
        // The random part of the pool may hold only numbers tried already,
        // or the pool shrank under the offset: try the start before giving
        // up on this size.
        if admitted.queued == 0 && offset > 0 {
            admitted = self.admit(digits, 0)?;
        }
        for line in &admitted.bad_terms {
            println!("{line}");
        }
        if admitted.claimed_elsewhere + admitted.tried > 0 || admitted.queued > 0 {
            println!(
                "queued {} {digits}-digit composites ({} claimed already, {} tried before); {} waiting",
                admitted.queued,
                admitted.claimed_elsewhere,
                admitted.tried,
                self.queue.len()
            );
        }
        Ok(admitted.queued)
    }

    fn admit(&mut self, digits: u32, offset: u64) -> Result<queue::Admitted> {
        let rows = self.client.composites(digits, offset, self.settings.batch)?;
        self.queue.admit(&mut self.db, rows, &self.in_flight, Instant::now(), now_ms())
    }

    /// Checks, in one request, whether numbers that waited past
    /// [`queue::FRESH_FOR`] are still composite, and drops those that are not.
    fn recheck_old(&mut self) -> Result<()> {
        let ids = self.queue.due_for_recheck(Instant::now());
        if ids.is_empty() {
            return Ok(());
        }
        let statuses = self.client.statuses(&ids)?;
        let gone = self.queue.apply_recheck(&mut self.db, ids.into_iter().zip(statuses).collect(), Instant::now(), now_ms())?;
        if gone > 0 {
            println!("dropped {gone} queued numbers factored elsewhere while they waited");
        }
        Ok(())
    }

    fn digits_label(&self) -> String {
        let Settings { digits_min, digits_max, .. } = self.settings;
        if digits_min == digits_max {
            digits_min.to_string()
        } else {
            format!("{digits_min}-{digits_max}")
        }
    }

    /// Queues a job, reporting finished results while the queue is full.
    fn dispatch(&mut self, mut job: Job, work_tx: &Sender<Job>, done_rx: &Receiver<Done>) -> Result<()> {
        self.in_flight.insert(job.id);
        loop {
            match work_tx.try_send(job) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(returned)) => {
                    job = returned;
                    match done_rx.recv_timeout(FULL_QUEUE_WAIT) {
                        Ok(done) => self.finish(done)?,
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => bail!("every factoring thread stopped"),
                    }
                }
                Err(TrySendError::Disconnected(_)) => bail!("every factoring thread stopped"),
            }
        }
    }

    /// Fails with [`QuotaStop`] once a budget reaches `--max-quota`, or with
    /// `--wait-for-quota` waits for the budgets to reset. Before waiting, the
    /// numbers already handed to the factoring threads finish and their
    /// reports go out, while the window still has room; numbers left in the
    /// queue are claimed again when taken if their claims lapse meanwhile.
    fn check_quota(&mut self, done_rx: &Receiver<Done>) -> Result<()> {
        let Err(error) = self.client.ensure_quota(self.settings.max_quota) else {
            return Ok(());
        };
        if !self.settings.wait_for_quota || !error.is::<QuotaStop>() {
            return Err(error);
        }
        while !self.in_flight.is_empty() {
            let done = done_rx.recv().context("every factoring thread stopped")?;
            self.finish(done)?;
        }
        self.flush_reports()?;
        self.client.wait_for_quota(self.settings.max_quota)?;
        Ok(())
    }

    fn drain(&mut self, done_rx: &Receiver<Done>) -> Result<()> {
        while let Ok(done) = done_rx.try_recv() {
            self.finish(done)?;
        }
        Ok(())
    }

    /// Looks the number up and returns a job, or logs why it is skipped.
    fn prepare(&mut self, expr: &str, skip_exhausted: bool) -> Result<Option<Job>> {
        let info = self.client.number(expr)?;
        let id = info.id();
        // Parsed before claiming, so a bad term is skipped without a database
        // row and without ending the run.
        let n = decimal(&info.term);
        let skip_reason = if info.status != "C" {
            Some(format!("status is {}, not C", info.status))
        } else if info.decimal_omitted {
            Some("factordb did not return its decimal expansion".to_string())
        } else if n.is_none() {
            Some("not a decimal term".to_string())
        } else if self.in_flight.contains(&id) {
            Some("already being factored".to_string())
        } else {
            let new = NewNumber {
                id,
                number: &info.term,
                digits: info.digits,
                engine: self.settings.engine_name,
                timeout_secs: self.settings.timeout_secs,
            };
            match self.db.claim(&new, skip_exhausted, now_ms())? {
                Claim::Claimed => None,
                Claim::Running => Some("another worker is factoring it".to_string()),
                Claim::Tried(reason) => Some(reason.to_string()),
            }
        };
        if let Some(reason) = skip_reason {
            println!("skip  {}: {reason}", label(&info.term, info.digits, id));
            return Ok(None);
        }
        let n = n.expect("a term that does not parse is skipped above");
        Ok(Some(Job { id, n, term: info.term, digits: info.digits }))
    }

    /// Reports, prints and logs one factoring thread's result.
    fn finish(&mut self, done: Done) -> Result<()> {
        let Done { job, result, seconds } = done;
        self.in_flight.remove(&job.id);
        let Found { factorization: result, check } =
            result.with_context(|| format!("factoring id {} failed", job.id))?;
        // The thread's time includes the cross-check, which has its own entry.
        let seconds = seconds - check.as_ref().map_or(0.0, |c| c.seconds);

        let factors: Vec<String> = result.reportable(&job.n).iter().map(ToString::to_string).collect();
        let fully = result.composites.is_empty();

        let disagreed = check.as_ref().is_some_and(|c| c.verdict == Verdict::Disagreed);
        if let Some(check) = &check {
            let millis = (check.seconds * 1000.0).round() as u64;
            let line = format!(
                "{} {}: rusqsieve alone gave {} in {millis} ms",
                match check.verdict {
                    Verdict::Agreed => "check agreed",
                    Verdict::Inconclusive => "check inconclusive",
                    Verdict::Disagreed => "FLAG  cross-check disagreed, not reporting",
                },
                label(&job.term, job.digits, job.id),
                check.factors.join(" "),
            );
            if disagreed {
                eprintln!("{line}");
            }
            println!("{line}");
        }

        // Recorded before reporting, so a failed report leaves the factors in
        // the database as `factored` rather than losing them.
        let status = if disagreed {
            Status::Flagged
        } else if factors.is_empty() {
            Status::NoFactor
        } else {
            Status::Factored
        };
        let rows = Factor::rows(&job.n, &result);
        let finished = Finished { status, factors: &rows, seconds, cross_check: check.as_ref() };
        self.db.record(job.id, &finished, now_ms())?;

        let millis = (seconds * 1000.0).round() as u64;
        if !factors.is_empty() && !self.settings.dry_run && !disagreed {
            // Its line is printed once the report's answer is in.
            self.pending.push(Pending { job, factors, fully, millis });
            if self.pending.len() >= self.settings.report_batch.max(1) {
                self.flush_reports()?;
            }
            return Ok(());
        }
        let note = if disagreed { "not reported: flagged" } else { "not reported: --dry-run" };
        print_result(&job, &factors, fully, millis, note);
        Ok(())
    }

    /// Sends the waiting reports in one request and prints their lines. A
    /// report factordb rejects is left in the database as `factored`, for
    /// `resubmit`, and the run goes on.
    fn flush_reports(&mut self) -> Result<()> {
        self.last_report = Instant::now();
        if self.pending.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        let reports: Vec<(u64, Vec<String>)> = pending.iter().map(|p| (p.job.id, p.factors.clone())).collect();
        let results = self.client.report_many(&reports)?;
        for (p, result) in pending.into_iter().zip(results) {
            let note = match result {
                Ok(reported) => {
                    self.db.mark_submitted(p.job.id, reported.credited, now_ms())?;
                    if self.client.has_token() {
                        format!("reported, {} credited", reported.credited)
                    } else {
                        "reported anonymously".to_string()
                    }
                }
                Err(e) => {
                    eprintln!("warning: id {}: {e:#}; kept for resubmit", p.job.id);
                    "report failed; kept for resubmit".to_string()
                }
            };
            print_result(&p.job, &p.factors, p.fully, p.millis, &note);
        }
        Ok(())
    }
}

fn print_result(job: &Job, factors: &[String], fully: bool, millis: u64, note: &str) {
    let summary = if factors.is_empty() {
        format!("no factor in {millis} ms")
    } else {
        format!(
            "{} in {millis} ms: {} ({note})",
            if fully { "fully factored" } else { "partly factored" },
            factors.join(" ")
        )
    };
    println!("{:<5} {}: {summary}", if factors.is_empty() { "none" } else { "found" }, label(&job.term, job.digits, job.id));
}

/// The value of a term made only of decimal digits. `BigUint`'s own parser
/// also takes a sign and `_` separators, which factordb never sends for a
/// plain number, so anything but digits counts as not decimal.
pub(crate) fn decimal(term: &str) -> Option<BigUint> {
    if term.is_empty() || !term.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    term.parse().ok()
}

pub(crate) fn label(term: &str, digits: u32, id: u64) -> String {
    // By characters, not bytes: a term that failed to parse may not be ASCII.
    let chars: Vec<char> = term.chars().collect();
    let term = if chars.len() <= 20 {
        term.to_string()
    } else {
        let head: String = chars[..8].iter().collect();
        let tail: String = chars[chars.len() - 8..].iter().collect();
        format!("{head}...{tail}")
    };
    format!("{term} ({digits} digits, id {id})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_abbreviate_long_terms() {
        assert_eq!(label("91", 2, 7), "91 (2 digits, id 7)");
        assert_eq!(
            label("1685893296508404504278958026900035216204249557900904371785789603253067", 70, 9),
            "16858932...03253067 (70 digits, id 9)"
        );
        // Non-ASCII terms are cut at characters, without panicking.
        assert_eq!(label(&"é".repeat(30), 70, 9), "éééééééé...éééééééé (70 digits, id 9)");
    }

    #[test]
    fn only_plain_digits_are_a_decimal_term() {
        assert_eq!(decimal("1234567"), Some(BigUint::from(1_234_567u32)));
        for bad in ["", "12_34", "+12", "2^127-1", "12 34", "١٢٣"] {
            assert_eq!(decimal(bad), None, "{bad:?}");
        }
    }
}
