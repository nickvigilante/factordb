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
use num_bigint::BigUint;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::ecm::Factorization;
use crate::state::CrossCheck;

/// Brings a database written by an older version up to `SCHEMA_VERSION`.
/// `SCHEMA` has already created anything missing, so only columns added to
/// existing tables need handling here.
fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version < 1 {
        let has_exponent: bool = conn.query_row(
            "SELECT count(*) > 0 FROM pragma_table_info('factors') WHERE name = 'exponent'",
            [],
            |row| row.get(0),
        )?;
        if !has_exponent {
            conn.execute_batch(
                "ALTER TABLE factors ADD COLUMN exponent INTEGER NOT NULL DEFAULT 1 CHECK (exponent >= 1)",
            )?;
        }
    }
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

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

-- One row per distinct factor found, prime or not, with how many times it
-- divides the number, so the product of factor^exponent over a number's rows
-- is the number itself. The index on the factor answers which numbers share
-- a factor.
CREATE TABLE IF NOT EXISTS factors (
    number_id INTEGER NOT NULL REFERENCES numbers (id) ON DELETE CASCADE,
    factor    TEXT    NOT NULL,
    prime     INTEGER NOT NULL,
    exponent  INTEGER NOT NULL DEFAULT 1 CHECK (exponent >= 1),
    PRIMARY KEY (number_id, factor)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS factors_by_value ON factors (factor);

-- For tuning how much ECM to run before the sieve: per number size, how big the
-- hardest factor was and how long those numbers took. The hardest factor is the
-- second-largest prime, the last one ECM must find before what is left is prime.
-- Never pruned: it has at most one row per number size, factor size and engine.
CREATE TABLE IF NOT EXISTS factor_stats (
    digits          INTEGER NOT NULL,
    hardest_digits  INTEGER NOT NULL,  -- 0 when not fully factored
    engine          TEXT    NOT NULL,
    count           INTEGER NOT NULL,
    seconds         REAL    NOT NULL,  -- total
    PRIMARY KEY (digits, hardest_digits, engine)
) WITHOUT ROWID;
";

/// Bumped whenever the schema changes; see `migrate`. Version 2 added
/// `factor_stats`, which `SCHEMA` creates on its own.
const SCHEMA_VERSION: i64 = 2;

/// Digits of the second-largest prime, counting repeats, or 0 when a factor is
/// still composite.
fn hardest_digits(factors: &[Factor]) -> usize {
    if factors.is_empty() || factors.iter().any(|f| !f.prime) {
        return 0;
    }
    let mut sizes: Vec<usize> =
        factors.iter().flat_map(|f| std::iter::repeat_n(f.value.len(), f.exponent as usize)).collect();
    sizes.sort_unstable();
    sizes.iter().rev().nth(1).copied().unwrap_or(0)
}

/// A number factored but not yet reported to factordb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreported {
    pub id: u64,
    pub factors: Vec<String>,
}

/// Numbers of one size whose hardest factor had one size.
#[derive(Debug, Clone, PartialEq)]
pub struct StatRow {
    pub digits: u32,
    pub hardest_digits: u32,
    pub engine: String,
    pub count: u64,
    pub seconds: f64,
}

/// One distinct factor of a number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Factor {
    pub value: String,
    /// A probable prime, as opposed to a composite cofactor left unsplit.
    pub prime: bool,
    pub exponent: u32,
}

impl Factor {
    /// The distinct factors in a factorization, with their multiplicities.
    /// The number itself, when nothing split it, is not a factor.
    pub fn rows(n: &BigUint, f: &Factorization) -> Vec<Factor> {
        let mut rows: Vec<Factor> = Vec::new();
        let tagged = f.primes.iter().map(|p| (p, true)).chain(f.composites.iter().map(|c| (c, false)));
        for (value, prime) in tagged.filter(|(value, _)| *value != n) {
            let value = value.to_string();
            match rows.iter_mut().find(|row| row.value == value) {
                Some(row) => row.exponent += 1,
                None => rows.push(Factor { value, prime, exponent: 1 }),
            }
        }
        rows
    }
}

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
    pub factors: &'a [Factor],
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
        migrate(&conn)?;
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
                tx.prepare("INSERT INTO factors (number_id, factor, prime, exponent) VALUES (?1, ?2, ?3, ?4)")?;
            for factor in result.factors {
                insert.execute(params![id as i64, factor.value, factor.prime, factor.exponent])?;
            }
        }
        tx.execute(
            "INSERT INTO factor_stats (digits, hardest_digits, engine, count, seconds)
             SELECT digits, ?2, engine, 1, ?3 FROM numbers WHERE id = ?1
             ON CONFLICT (digits, hardest_digits, engine) DO UPDATE SET
                 count = count + 1, seconds = seconds + excluded.seconds",
            params![id as i64, hardest_digits(result.factors) as i64, result.seconds],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn stats(&self) -> Result<Vec<StatRow>> {
        let mut query = self.conn.prepare(
            "SELECT digits, hardest_digits, engine, count, seconds FROM factor_stats
             ORDER BY engine, digits, hardest_digits",
        )?;
        let rows = query.query_map([], |row| {
            Ok(StatRow {
                digits: row.get(0)?,
                hardest_digits: row.get(1)?,
                engine: row.get(2)?,
                count: row.get::<_, i64>(3)? as u64,
                seconds: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Numbers factored but never reported, oldest first, with their factors in
    /// increasing order. Only rows unchanged since `before_ms`, so a running
    /// worker's result, which it reports seconds after recording, is left to it.
    pub fn unreported(&self, before_ms: u64, limit: u64) -> Result<Vec<Unreported>> {
        let mut numbers = self.conn.prepare(
            "SELECT id FROM numbers WHERE status = ?1 AND modified < ?2 ORDER BY modified, id LIMIT ?3",
        )?;
        let ids: Vec<i64> = numbers
            .query_map(
                params![Status::Factored.as_str(), before_ms as i64, limit.min(i64::MAX as u64) as i64],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        let mut factors =
            self.conn.prepare("SELECT factor FROM factors WHERE number_id = ?1 ORDER BY length(factor), factor")?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let values: Vec<String> = factors.query_map([id], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
            if !values.is_empty() {
                out.push(Unreported { id: id as u64, factors: values });
            }
        }
        Ok(out)
    }

    pub fn mark_submitted(&mut self, id: u64, credited: u64, now_ms: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE numbers SET status = ?2, credited = ?3, modified = ?4 WHERE id = ?1",
            params![id as i64, Status::Submitted.as_str(), credited as i64, now_ms as i64],
        )?;
        Ok(())
    }

    /// Renews this worker's claim on a number it is about to factor, so a
    /// number that waited in the local queue is not taken for a dead worker's
    /// claim. `claimed_ms` is the time the claim was made or last renewed:
    /// the row still carrying it is what shows the claim is this worker's,
    /// since cleanup may have cancelled it as stale and another worker
    /// claimed it again. Returns false if the claim is no longer this one.
    pub fn renew(&mut self, id: u64, claimed_ms: u64, now_ms: u64) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE numbers SET modified = ?3 WHERE id = ?1 AND status = 'queued' AND modified = ?2",
            params![id as i64, claimed_ms as i64, now_ms as i64],
        )?;
        Ok(changed == 1)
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
        let factors = [
            Factor { value: "7".into(), prime: true, exponent: 1 },
            Factor { value: "143".into(), prime: false, exponent: 1 },
        ];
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
    fn a_renewed_claim_must_still_be_this_workers() {
        let mut db = temp_db("renew", 10_000_000);
        // Worker A claims at t=100 and renews at t=200: its claim, so renewed.
        assert_eq!(db.claim(&number(1, 60), true, 100).unwrap(), Claim::Claimed);
        assert!(db.renew(1, 100, 200).unwrap());
        // While A's number waits, cleanup (anyone's) cancels it as stale and
        // worker B claims it at t=900. A's renewal with its own time fails, and
        // A's fresh claim attempt sees B's.
        db.cleanup(900, Duration::from_secs(3600), Duration::from_millis(500)).unwrap();
        assert_eq!(status_of(&db, 1).as_deref(), Some("cancelled"));
        assert_eq!(db.claim(&number(1, 60), true, 900).unwrap(), Claim::Claimed);
        assert!(!db.renew(1, 200, 1000).unwrap());
        assert_eq!(db.claim(&number(1, 60), true, 1000).unwrap(), Claim::Running);
        // A finished number is not renewed either.
        finish(&mut db, 1, Status::NoFactor, 1100);
        assert!(!db.renew(1, 900, 1200).unwrap());
    }

    fn big(s: &str) -> BigUint {
        s.parse().unwrap()
    }

    #[test]
    fn rows_count_repeated_factors() {
        // 3^2 * 7^3 * 1001 with 1001 left unsplit: 3087 * 1001 = 3090087.
        let n = big("3090087");
        let f = Factorization {
            primes: vec![big("3"), big("3"), big("7"), big("7"), big("7")],
            composites: vec![big("1001")],
        };
        let rows = Factor::rows(&n, &f);
        assert_eq!(
            rows,
            [
                Factor { value: "3".into(), prime: true, exponent: 2 },
                Factor { value: "7".into(), prime: true, exponent: 3 },
                Factor { value: "1001".into(), prime: false, exponent: 1 },
            ]
        );
        let product: BigUint = rows.iter().map(|r| big(&r.value).pow(r.exponent)).product();
        assert_eq!(product, n);
        let unsplit = Factorization { primes: vec![], composites: vec![n.clone()] };
        assert!(Factor::rows(&n, &unsplit).is_empty());
    }

    #[test]
    fn stats_keep_the_hardest_factor_size_and_outlive_cleanup() {
        let mut db = temp_db("stats", 10_000_000);
        // `number` is 1001 (4 digits) = 7 * 11 * 13; the hardest factor, 11, has 2 digits.
        let factors = ["7", "11", "13"].map(|p| Factor { value: p.into(), prime: true, exponent: 1 });
        for id in [1, 2] {
            db.claim(&number(id, 60), true, 0).unwrap();
            let done = Finished { status: Status::Factored, factors: &factors, seconds: 1.0, cross_check: None };
            db.record(id, &done, 0).unwrap();
            db.mark_submitted(id, 0, 0).unwrap();
        }
        db.claim(&number(3, 60), true, 0).unwrap();
        let none = Finished { status: Status::NoFactor, factors: &[], seconds: 60.0, cross_check: None };
        db.record(3, &none, 0).unwrap();

        db.cleanup(10 * 3_600_000, Duration::from_secs(3600), Duration::from_secs(3600)).unwrap();
        let row = |hardest_digits, count, seconds| StatRow {
            digits: 4,
            hardest_digits,
            engine: "hybrid".into(),
            count,
            seconds,
        };
        assert_eq!(db.stats().unwrap(), [row(0, 1, 60.0), row(2, 2, 2.0)]);
    }

    #[test]
    fn unreported_lists_only_old_factored_rows() {
        let mut db = temp_db("unreported", 10_000_000);
        for id in 1..=5 {
            db.claim(&number(id, 60), true, 0).unwrap();
        }
        finish(&mut db, 1, Status::Factored, 1_000);
        finish(&mut db, 2, Status::Factored, 2_000);
        finish(&mut db, 3, Status::Flagged, 1_000);
        finish(&mut db, 4, Status::Factored, 1_000);
        db.mark_submitted(4, 0, 1_000).unwrap();
        // Recorded just now, so a running worker is still reporting it.
        finish(&mut db, 5, Status::Factored, 9_000);

        let rows = db.unreported(5_000, 100).unwrap();
        let factors = vec!["7".to_string(), "143".to_string()];
        assert_eq!(rows, [Unreported { id: 1, factors: factors.clone() }, Unreported { id: 2, factors }]);
        assert_eq!(db.unreported(5_000, 1).unwrap().len(), 1);
    }

    #[test]
    fn exponents_are_stored() {
        let mut db = temp_db("exponent", 10_000_000);
        db.claim(&number(1, 60), true, 0).unwrap();
        let factors = [Factor { value: "7".into(), prime: true, exponent: 2 }];
        let result = Finished { status: Status::Factored, factors: &factors, seconds: 0.0, cross_check: None };
        db.record(1, &result, 1).unwrap();
        let exponent: i64 =
            db.conn.query_row("SELECT exponent FROM factors WHERE number_id = 1", [], |row| row.get(0)).unwrap();
        assert_eq!(exponent, 2);
    }

    #[test]
    fn migrates_a_database_without_exponents() {
        let dir = std::env::temp_dir().join(format!("factordb-db-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.sqlite");
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE factors (number_id INTEGER NOT NULL, factor TEXT NOT NULL, prime INTEGER NOT NULL,
                                   PRIMARY KEY (number_id, factor)) WITHOUT ROWID;
             INSERT INTO factors VALUES (1, '7', 1);",
        )
        .unwrap();
        drop(old);
        let db = Db::open(&path, 10_000_000).unwrap();
        let exponent: i64 = db.conn.query_row("SELECT exponent FROM factors", [], |row| row.get(0)).unwrap();
        assert_eq!(exponent, 1);
        let version: i64 = db.conn.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn hardest_factor_is_the_second_largest_prime() {
        let f = |value: &str, prime, exponent| Factor { value: value.into(), prime, exponent };
        assert_eq!(hardest_digits(&[f("7", true, 1), f("1009", true, 1), f("100003", true, 1)]), 4);
        // A repeated largest prime is its own second-largest.
        assert_eq!(hardest_digits(&[f("7", true, 1), f("1009", true, 2)]), 4);
        assert_eq!(hardest_digits(&[f("7", true, 1), f("143", false, 1)]), 0);
        assert_eq!(hardest_digits(&[]), 0);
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
