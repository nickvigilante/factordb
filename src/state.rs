use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// factordb blocks an address for an hour after repeated refusals, so a run
/// after a 429 waits at least that long rather than risk extending the block.
pub const LOCKOUT_SECS: u64 = 60 * 60;

const LOCKOUT_FILE: &str = "lockout.json";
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
        let path = self.dir.join(LOCKOUT_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
        };
        let lockout: Lockout = serde_json::from_str(&text).context("lockout.json is corrupt")?;
        let until = lockout.at + LOCKOUT_SECS;
        Ok((now < until).then(|| (until - now, lockout.reason)))
    }

    pub fn record_lockout(&self, now: u64, reason: &str) -> Result<()> {
        let lockout = Lockout { at: now, reason: reason.to_string() };
        let path = self.dir.join(LOCKOUT_FILE);
        fs::write(&path, serde_json::to_string_pretty(&lockout)?).with_context(|| format!("could not write {}", path.display()))?;
        Ok(())
    }

    pub fn log_event(&self, event: &serde_json::Value) -> Result<()> {
        let path = self.dir.join(PRIMALITY_FILE);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("could not open {}", path.display()))?;
        writeln!(file, "{event}").with_context(|| format!("could not write {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockout_lasts_an_hour() {
        let dir = std::env::temp_dir().join(format!("factordb-test-lockout-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let state = State::open(dir).unwrap();
        assert!(state.lockout_remaining(1_000).unwrap().is_none());
        state.record_lockout(1_000, "HTTP 429").unwrap();
        assert_eq!(
            state.lockout_remaining(1_000 + 60).unwrap(),
            Some((LOCKOUT_SECS - 60, "HTTP 429".to_string()))
        );
        assert!(state.lockout_remaining(1_000 + LOCKOUT_SECS).unwrap().is_none());
    }
}
