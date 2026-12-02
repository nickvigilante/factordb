//! The worker's record of every number it has claimed, in SQLite.
//!
//! SQLite transactions are serializable, and in WAL mode with a busy timeout
//! several worker processes can share one database file on a local disk:
//! claiming a number happens in a single write transaction, so two workers
//! never factor the same number. Within a process only the API thread holds
//! the connection.
//!
//! Finished rows are deleted once they are old enough, and the file has a
//! size limit, so a long run cannot fill the disk.

use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::state::CrossCheck;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS numbers (
    id           INTEGER PRIMARY KEY,  -- factordb's id
    number       TEXT    NOT NULL,
    digits       INTEGER NOT NULL,
    status       TEXT    NOT NULL CHECK (status IN
                     ('queued', 'factored', 'submitted', 'no_factor', 'flagged', 'cancelled')),
    engine       TEXT    NOT NULL,
    timeout_secs INTEGER NOT NULL,
    seconds      REAL,
    credited     INTEGER NOT NULL DEFAULT 0,
    cross_check  TEXT,                 -- JSON
    modified     INTEGER NOT NULL      -- Unix time in milliseconds
);
CREATE INDEX IF NOT EXISTS numbers_by_status ON numbers (status, modified);

-- One row per distinct factor found, prime or not. The index on the factor
-- answers which numbers share a factor.
CREATE TABLE IF NOT EXISTS factors (
    number_id INTEGER NOT NULL REFERENCES numbers (id) ON DELETE CASCADE,
    factor    TEXT    NOT NULL,
    prime     INTEGER NOT NULL,
    PRIMARY KEY (number_id, factor)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS factors_by_value ON factors (factor);
";

/// When the size limit is hit, rows are trimmed down to this fraction of it,
/// so the next few results do not trigger another trim straight away.
const TRIM_TARGET: f64 = 0.9;

/// SQLite itself refuses to grow the file past the limit by this factor, in
/// case the trimming logic ever fails to keep up.
const HARD_LIMIT_FACTOR: f64 = 1.25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Claimed by a worker and waiting for or being factored.
    Queued,
    /// Factored but not reported: a dry run, or the report failed.
    Factored,
    Submitted,
    /// Ran for the whole timeout without finding a factor.
    NoFactor,
    /// The cross-check disagreed, so nothing was reported. Kept for review.
    Flagged,
    /// The run stopped first, or the claim went stale after a crash.
    Cancelled,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Factored => "factored",
            Status::Submitted => "submitted",
            Status::NoFactor => "no_factor",
            Status::Flagged => "flagged",
            Status::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    Claimed,
    /// Another worker, or this one, already has it queued.
    Running,
    /// Not worth trying again: this engine already gave up on it with at least
    /// this timeout, or a cross-check flagged it.
    Tried(&'static str),
}

pub struct NewNumber<'a> {
    pub id: u64,
    pub number: &'a str,
    pub digits: u32,
    pub engine: &'a str,
    pub timeout_secs: u64,
}

pub struct Finished<'a> {
    pub status: Status,
    /// Each factor found and whether it is a probable prime.
    pub factors: &'a [(String, bool)],
    pub seconds: f64,
    pub cross_check: Option<&'a CrossCheck>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Cleanup {
    pub stale: usize,
    pub expired: usize,
    /// Rows deleted early, before their retention ran out, to stay under the size limit.
    pub trimmed: usize,
    pub bytes: u64,
}

pub struct Db {
    conn: Connection,
    max_bytes: u64,
}

impl Db {
    pub fn open(path: &Path, max_bytes: u64) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("could not open {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(10))?;
        // Only takes effect while the file is still empty, which is when it matters.
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            bail!("{} cannot use write-ahead logging (got {mode}); is it on a network drive?", path.display());
        }
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
        let hard_pages = ((max_bytes as f64 * HARD_LIMIT_FACTOR) as u64 / page_size as u64).max(64);
        let _: i64 = conn.query_row(&format!("PRAGMA max_page_count = {hard_pages}"), [], |row| row.get(0))?;
        Ok(Self { conn, max_bytes })
    }

    /// Claims a number for this worker, unless it is already queued or, with
    /// `skip_tried`, not worth trying again.
    pub fn claim(&mut self, new: &NewNumber, skip_tried: bool, now_ms: u64) -> Result<Claim> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT status, engine, timeout_secs FROM numbers WHERE id = ?1",
                [new.id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((status, engine, timeout_secs)) = existing {
            if status == Status::Queued.as_str() {
                return Ok(Claim::Running);
            }
            if skip_tried && status == Status::Flagged.as_str() {
                return Ok(Claim::Tried("a cross-check flagged it"));
            }
            if skip_tried
                && status == Status::NoFactor.as_str()
                && engine == new.engine
                && timeout_secs >= new.timeout_secs as i64
            {
                return Ok(Claim::Tried("already tried for at least as long without success"));
            }
        }
        tx.execute("DELETE FROM factors WHERE number_id = ?1", [new.id as i64])?;
        tx.execute(
            "INSERT INTO numbers (id, number, digits, status, engine, timeout_secs, modified)
             VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6)
             ON CONFLICT (id) DO UPDATE SET
                 number = excluded.number, digits = excluded.digits, status = 'queued',
                 engine = excluded.engine, timeout_secs = excluded.timeout_secs,
                 seconds = NULL, credited = 0, cross_check = NULL, modified = excluded.modified",
            params![new.id as i64, new.number, new.digits, new.engine, new.timeout_secs as i64, now_ms as i64],
        )?;
        tx.commit()?;
        Ok(Claim::Claimed)
    }

    pub fn record(&mut self, id: u64, result: &Finished, now_ms: u64) -> Result<()> {
        let cross_check = result.cross_check.map(serde_json::to_string).transpose()?;
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE numbers SET status = ?2, seconds = ?3, cross_check = ?4, modified = ?5 WHERE id = ?1",
            params![id as i64, result.status.as_str(), result.seconds, cross_check, now_ms as i64],
        )?;
        tx.execute("DELETE FROM factors WHERE number_id = ?1", [id as i64])?;
        {
            let mut insert =
                tx.prepare("INSERT OR IGNORE INTO factors (number_id, factor, prime) VALUES (?1, ?2, ?3)")?;
            for (factor, prime) in result.factors {
                insert.execute(params![id as i64, factor, prime])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_submitted(&mut self, id: u64, credited: u64, now_ms: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE numbers SET status = ?2, credited = ?3, modified = ?4 WHERE id = ?1",
            params![id as i64, Status::Submitted.as_str(), credited as i64, now_ms as i64],
        )?;
        Ok(())
    }

    /// Releases claims this worker will not finish.
    pub fn cancel(&mut self, ids: impl IntoIterator<Item = u64>, now_ms: u64) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for id in ids {
            tx.execute(
                "UPDATE numbers SET status = ?2, modified = ?3 WHERE id = ?1 AND status = 'queued'",
                params![id as i64, Status::Cancelled.as_str(), now_ms as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Cancels claims older than `stale`, deletes submitted and cancelled rows
    /// older than `retain`, then enforces the size limit.
    pub fn cleanup(&mut self, now_ms: u64, retain: Duration, stale: Duration) -> Result<Cleanup> {
        let before = |age: Duration| now_ms.saturating_sub(age.as_millis() as u64) as i64;
        let mut report = Cleanup::default();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        report.stale = tx.execute(
            "UPDATE numbers SET status = 'cancelled', modified = ?2 WHERE status = 'queued' AND modified < ?1",
            params![before(stale), now_ms as i64],
        )?;
        report.expired = tx.execute(
            "DELETE FROM numbers WHERE status IN ('submitted', 'cancelled') AND modified < ?1",
            [before(retain)],
        )?;
        tx.commit()?;

        if self.used_bytes()? > self.max_bytes {
            report.trimmed = self.trim()?;
        }
        self.conn.execute_batch("PRAGMA incremental_vacuum")?;
        report.bytes = self.used_bytes()?;
        if report.bytes > self.max_bytes {
            bail!(
                "the database holds {} MB of unfinished, flagged or unreported rows, over its {} MB limit; \
                 raise --max-db-mb or review those rows",
                report.bytes / 1_000_000,
                self.max_bytes / 1_000_000
            );
        }
        Ok(report)
    }

    /// Deletes every submitted and cancelled row, then the oldest numbers that
    /// found no factor, until the database is back under the trim target.
    /// Forgetting a no-factor result only means it may be tried again.
    fn trim(&mut self) -> Result<usize> {
        let target = (self.max_bytes as f64 * TRIM_TARGET) as u64;
        let mut deleted = self
            .conn
            .execute("DELETE FROM numbers WHERE status IN ('submitted', 'cancelled')", [])?;
        let failures: i64 =
            self.conn.query_row("SELECT count(*) FROM numbers WHERE status = 'no_factor'", [], |row| row.get(0))?;
        // A twentieth at a time stops close to the target at any table size.
        let chunk = (failures / 20).max(1);
        while self.used_bytes()? > target {
            let n = self.conn.execute(
                "DELETE FROM numbers WHERE id IN
                     (SELECT id FROM numbers WHERE status = 'no_factor' ORDER BY modified LIMIT ?1)",
                [chunk],
            )?;
            if n == 0 {
                break;
            }
            deleted += n;
        }
        Ok(deleted)
    }

    /// Bytes in pages that hold data, not counting free pages awaiting vacuum.
    pub fn used_bytes(&self) -> Result<u64> {
        let pragma = |name: &str| -> Result<u64> {
            let value: i64 = self.conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))?;
            Ok(value as u64)
        };
        Ok((pragma("page_count")? - pragma("freelist_count")?) * pragma("page_size")?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str, max_bytes: u64) -> Db {
        let dir = std::env::temp_dir().join(format!("factordb-db-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Db::open(&dir.join("test.sqlite"), max_bytes).unwrap()
    }

    fn number(id: u64, timeout_secs: u64) -> NewNumber<'static> {
        NewNumber { id, number: "1001", digits: 4, engine: "hybrid", timeout_secs }
    }

    fn finish(db: &mut Db, id: u64, status: Status, now_ms: u64) {
        let factors = [("7".to_string(), true), ("143".to_string(), false)];
        let result = Finished { status, factors: &factors, seconds: 1.0, cross_check: None };
        db.record(id, &result, now_ms).unwrap();
    }

    fn status_of(db: &Db, id: u64) -> Option<String> {
        db.conn
            .query_row("SELECT status FROM numbers WHERE id = ?1", [id as i64], |row| row.get(0))
            .optional()
            .unwrap()
    }

    #[test]
    fn claims_are_exclusive_and_respect_earlier_failures() {
        let mut db = temp_db("claim", 10_000_000);
        assert_eq!(db.claim(&number(1, 60), true, 0).unwrap(), Claim::Claimed);
        assert_eq!(db.claim(&number(1, 60), true, 0).unwrap(), Claim::Running);

        finish(&mut db, 1, Status::NoFactor, 1);
        assert!(matches!(db.claim(&number(1, 60), true, 2).unwrap(), Claim::Tried(_)));
        // A longer timeout, another engine or an explicit request tries again.
        assert_eq!(db.claim(&number(1, 120), true, 3).unwrap(), Claim::Claimed);
        finish(&mut db, 1, Status::NoFactor, 4);
        let other = NewNumber { engine: "other", ..number(1, 60) };
        assert_eq!(db.claim(&other, true, 5).unwrap(), Claim::Claimed);
        finish(&mut db, 1, Status::Flagged, 6);
        assert!(matches!(db.claim(&number(1, 60), true, 7).unwrap(), Claim::Tried(_)));
        assert_eq!(db.claim(&number(1, 60), false, 8).unwrap(), Claim::Claimed);
    }

    #[test]
    fn factors_are_indexed_by_value() {
        let mut db = temp_db("factors", 10_000_000);
        for id in [1, 2] {
            db.claim(&number(id, 60), true, 0).unwrap();
            finish(&mut db, id, Status::Factored, 1);
        }
        let ids: Vec<i64> = db
            .conn
            .prepare("SELECT number_id FROM factors WHERE factor = '143' AND prime = 0 ORDER BY number_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(ids, [1, 2]);
    }

    #[test]
    fn cleanup_expires_finished_rows_and_stale_claims() {
        let mut db = temp_db("cleanup", 10_000_000);
        let hour = Duration::from_secs(3600);
        for id in 1..=5 {
            db.claim(&number(id, 60), true, 0).unwrap();
        }
        finish(&mut db, 1, Status::Factored, 0);
        db.mark_submitted(1, 0, 0).unwrap();
        finish(&mut db, 2, Status::NoFactor, 0);
        finish(&mut db, 3, Status::Flagged, 0);
        db.cancel([4], 0).unwrap();
        // Number 5 stays queued, as if its worker crashed.

        let now = 2 * 3_600_000;
        let report = db.cleanup(now, hour, hour).unwrap();
        assert_eq!((report.stale, report.expired, report.trimmed), (1, 2, 0));
        assert_eq!(status_of(&db, 1), None);
        assert_eq!(status_of(&db, 4), None);
        assert_eq!(status_of(&db, 2).as_deref(), Some("no_factor"));
        assert_eq!(status_of(&db, 3).as_deref(), Some("flagged"));
        assert_eq!(status_of(&db, 5).as_deref(), Some("cancelled"));
        let leftover: i64 = db.conn.query_row("SELECT count(*) FROM factors", [], |row| row.get(0)).unwrap();
        assert_eq!(leftover, 4, "the deleted rows' factors go with them");
    }

    #[test]
    fn size_limit_trims_oldest_failures_first() {
        // About 180 kB of rows: over the 160 kB limit, under SQLite's 200 kB hard cap.
        let mut db = temp_db("trim", 160_000);
        let big = "9".repeat(1_500);
        for id in 1..=110u64 {
            let new = NewNumber { number: &big, ..number(id, 60) };
            db.claim(&new, true, id).unwrap();
            finish(&mut db, id, Status::NoFactor, id);
        }
        let report = db.cleanup(1_000, Duration::from_secs(3600), Duration::from_secs(3600)).unwrap();
        assert!(report.trimmed > 0);
        assert!(report.bytes <= 160_000, "{} bytes", report.bytes);
        assert_eq!(status_of(&db, 1), None, "the oldest went first");
        assert_eq!(status_of(&db, 110).as_deref(), Some("no_factor"));
    }

    #[test]
    fn sqlite_refuses_to_grow_past_the_hard_limit() {
        let mut db = temp_db("hard", 100_000);
        let big = "9".repeat(10_000);
        let filled = (1..=100u64).try_for_each(|id| {
            let new = NewNumber { number: &big, ..number(id, 60) };
            db.claim(&new, true, id).map(|_| ())
        });
        assert!(filled.is_err(), "inserting 1 MB into a 100 kB database should fail");
    }
}
