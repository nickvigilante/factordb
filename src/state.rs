use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// factordb blocks an address for an hour after repeated refusals, so a run
/// after a 429 waits at least that long rather than risk extending the block.
pub const LOCKOUT_SECS: u64 = 60 * 60;

const LOCKOUT_FILE: &str = "lockout.json";
const RESULTS_FILE: &str = "results.jsonl";
const PRIMALITY_FILE: &str = "primality.jsonl";

#[derive(Clone)]
pub struct State {
    dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Lockout {
    at: u64,
    reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    FullyFactored,
    PartlyFactored,
    NoFactor,
    Skipped,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub time: u64,
    pub id: Option<u64>,
    pub number: String,
    pub status: String,
    pub outcome: Outcome,
    pub factors: Vec<String>,
    pub seconds: f64,
    pub timeout_secs: u64,
    pub reported: bool,
    #[serde(default)]
    pub credited: u64,
    /// Which factoring method produced this record. Absent in records written
    /// before the sieve was added, which came from GMP-ECM alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_check: Option<CrossCheck>,
}

/// A second, independent factorization of a sampled number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrossCheck {
    pub verdict: Verdict,
    pub seconds: f64,
    pub factors: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Both factored the number completely, into the same primes.
    Agreed,
    /// Both factored it completely into different primes, or one result does
    /// not multiply back to the number: one of the methods has a bug.
    Disagreed,
    /// At least one stopped before factoring the number completely.
    Inconclusive,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl State {
    pub fn open(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
        Ok(Self { dir })
    }

    pub fn default_dir() -> Result<PathBuf> {
        let base = match std::env::var_os("XDG_STATE_HOME") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
                .join(".local")
                .join("state"),
        };
        Ok(base.join("factordb"))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Seconds left in the lockout and the reason it started, if one is active.
    pub fn lockout_remaining(&self, now: u64) -> Result<Option<(u64, String)>> {
        let text = match fs::read_to_string(self.dir.join(LOCKOUT_FILE)) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let lockout: Lockout = serde_json::from_str(&text).context("lockout.json is corrupt")?;
        let until = lockout.at + LOCKOUT_SECS;
        Ok((now < until).then(|| (until - now, lockout.reason)))
    }

    pub fn record_lockout(&self, now: u64, reason: &str) -> Result<()> {
        let lockout = Lockout { at: now, reason: reason.to_string() };
        fs::write(self.dir.join(LOCKOUT_FILE), serde_json::to_string_pretty(&lockout)?)?;
        Ok(())
    }

    pub fn log(&self, record: &Record) -> Result<()> {
        self.append(RESULTS_FILE, &serde_json::to_string(record)?)
    }

    pub fn log_event(&self, event: &serde_json::Value) -> Result<()> {
        self.append(PRIMALITY_FILE, &event.to_string())
    }

    fn append(&self, file_name: &str, line: &str) -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(file_name))?;
        writeln!(file, "{line}")?;
        Ok(())
    }

    /// Ids of numbers on which ECM already ran at least `timeout_secs` and
    /// found nothing: rerunning the same effort is unlikely to do better.
    /// Numbers `engine` already gave up on with at least this timeout. Another
    /// engine's failures do not count: the sieve can finish what ECM could not.
    pub fn exhausted(&self, timeout_secs: u64, engine: &str) -> Result<HashSet<u64>> {
        let file = match fs::File::open(self.dir.join(RESULTS_FILE)) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(HashSet::new()),
            Err(e) => return Err(e.into()),
        };
        let mut ids = HashSet::new();
        for line in BufReader::new(file).lines() {
            let Ok(record) = serde_json::from_str::<Record>(&line?) else {
                continue;
            };
            if record.outcome == Outcome::NoFactor
                && record.timeout_secs >= timeout_secs
                && record.engine.as_deref() == Some(engine)
            {
                ids.extend(record.id);
            }
        }
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state(name: &str) -> State {
        let dir = std::env::temp_dir().join(format!("factordb-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        State::open(dir).unwrap()
    }

    #[test]
    fn lockout_lasts_an_hour() {
        let state = temp_state("lockout");
        assert!(state.lockout_remaining(1_000).unwrap().is_none());
        state.record_lockout(1_000, "HTTP 429").unwrap();
        assert_eq!(
            state.lockout_remaining(1_000 + 60).unwrap(),
            Some((LOCKOUT_SECS - 60, "HTTP 429".to_string()))
        );
        assert!(state.lockout_remaining(1_000 + LOCKOUT_SECS).unwrap().is_none());
    }

    fn record(id: u64, outcome: Outcome, timeout_secs: u64) -> Record {
        Record {
            time: 0,
            id: Some(id),
            number: String::new(),
            status: "C".into(),
            outcome,
            factors: vec![],
            seconds: 0.0,
            timeout_secs,
            reported: false,
            credited: 0,
            engine: Some("hybrid".into()),
            cross_check: None,
        }
    }

    #[test]
    fn exhausted_respects_timeout() {
        let state = temp_state("exhausted");
        state.log(&record(1, Outcome::NoFactor, 60)).unwrap();
        state.log(&record(2, Outcome::FullyFactored, 60)).unwrap();
        state.log(&record(3, Outcome::NoFactor, 10)).unwrap();
        state.log(&Record { engine: None, ..record(4, Outcome::NoFactor, 60) }).unwrap();
        assert_eq!(state.exhausted(60, "hybrid").unwrap(), HashSet::from([1]));
        assert_eq!(state.exhausted(10, "hybrid").unwrap(), HashSet::from([1, 3]));
        assert!(state.exhausted(10, "other").unwrap().is_empty());
    }
}
