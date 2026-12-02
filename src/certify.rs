//! Proves probable primes with an external ECPP program and uploads the
//! primality certificates to factordb.
//!
//! factordb proves numbers under 300 digits itself and declines certificates
//! for them; above that, a PRP stays a PRP until someone uploads a certificate.
//! The certificates are uploaded in Primo's text format, which factordb's
//! verifier reads whichever program wrote it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use num_bigint::BigUint;
use wait_timeout::ChildExt;

use crate::client::Client;

/// The program that writes certificates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Generator {
    /// `ecpp` from CM by Andreas Enge, which also writes a Primo-format copy.
    Cm,
}

impl Generator {
    pub fn default_program(self) -> &'static str {
        match self {
            Generator::Cm => "ecpp",
        }
    }
}

/// What one attempt to certify a number came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Primo-format certificate text.
    Certificate(String),
    TimedOut,
    /// The program failed; the reason, with the tail of its log.
    Failed(String),
}

/// Proves `n` prime with `generator`, working in `dir`, which must be empty
/// or absent; it is left in place for the caller to remove.
pub fn certify(generator: Generator, program: &Path, n: &BigUint, dir: &Path, timeout: Duration) -> Result<Outcome> {
    fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    match generator {
        Generator::Cm => certify_cm(program, n, dir, timeout),
    }
}

fn certify_cm(program: &Path, n: &BigUint, dir: &Path, timeout: Duration) -> Result<Outcome> {
    let cert = dir.join("cert");
    let log_path = dir.join("ecpp.log");
    let log = fs::File::create(&log_path)?;
    // -c checks the certificate before it is uploaded: cheap next to proving
    // it, and it keeps broken certificates off factordb's verifier.
    let mut child = Command::new(program)
        .arg("-n")
        .arg(n.to_string())
        .arg("-f")
        .arg(&cert)
        .arg("-c")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .with_context(|| format!("could not start {}", program.display()))?;
    let Some(status) = child.wait_timeout(timeout)? else {
        child.kill()?;
        child.wait()?;
        return Ok(Outcome::TimedOut);
    };
    let primo = cert.with_extension("primo");
    if !status.success() || !primo.is_file() {
        let tail = fs::read_to_string(&log_path).unwrap_or_default();
        let tail: Vec<&str> = tail.lines().rev().take(5).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Ok(Outcome::Failed(format!("{} exited with {status}: {}", program.display(), tail.join(" | "))));
    }
    let text = fs::read_to_string(&primo)?;
    check_primo_candidate(&text, n)?;
    Ok(Outcome::Certificate(text))
}

/// Guards against uploading a certificate for the wrong number: Primo files
/// name their number in the `[Candidate]` section as `N=0x...`.
fn check_primo_candidate(text: &str, n: &BigUint) -> Result<()> {
    let mut in_candidate = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_candidate = line == "[Candidate]";
        } else if in_candidate && let Some(hex) = line.strip_prefix("N=0x").or_else(|| line.strip_prefix("N=0X")) {
            let value = BigUint::parse_bytes(hex.as_bytes(), 16).context("unreadable N in the certificate")?;
            if value != *n {
                bail!("the certificate proves a different number");
            }
            return Ok(());
        }
    }
    bail!("the certificate has no [Candidate] N= line")
}

/// The directory a number's attempt works in.
pub fn work_dir(base: &Path, id: u64) -> PathBuf {
    base.join(id.to_string())
}

/// For a log line: how long an attempt took.
pub fn elapsed(start: Instant) -> String {
    let secs = start.elapsed().as_secs_f64();
    if secs < 120.0 { format!("{secs:.1} s") } else { format!("{:.1} min", secs / 60.0) }
}

pub struct Settings {
    pub count: u64,
    pub min_digits: u64,
    pub generator: Generator,
    pub program: PathBuf,
    pub timeout: Duration,
    pub work_dir: PathBuf,
    pub max_quota: f64,
    /// Generate certificates but keep them in `work_dir` instead of uploading.
    pub dry_run: bool,
}

/// Every client asking for the smallest uncertified PRPs gets the same list,
/// so this many times `count` are fetched and picked from at random, making
/// it less likely to duplicate someone else's work.
const POOL_FACTOR: u64 = 10;

pub fn run(client: &mut Client, settings: &Settings) -> Result<()> {
    let pool = (settings.count.saturating_mul(POOL_FACTOR)).clamp(20, 32_000) as u32;
    let mut candidates = client.uncertified_prps(settings.min_digits, pool)?;
    if candidates.is_empty() {
        eprintln!("no uncertified PRPs from {} digits up", settings.min_digits);
        return Ok(());
    }
    shuffle(&mut candidates);
    eprintln!(
        "{} uncertified PRPs from {} digits up; certifying {} at random with {:?}",
        candidates.len(),
        candidates.iter().map(|c| c.digits).min().unwrap_or(0),
        settings.count.min(candidates.len() as u64),
        settings.generator
    );

    let (mut uploaded, mut failed) = (0, 0);
    for candidate in candidates.into_iter().take(settings.count as usize) {
        let label = format!("id {} ({} digits)", candidate.fid, candidate.digits);
        let n = BigUint::parse_bytes(candidate.hex.as_bytes(), 16)
            .with_context(|| format!("{label}: unreadable value"))?;
        let dir = work_dir(&settings.work_dir, candidate.fid);
        let start = Instant::now();
        match certify(settings.generator, &settings.program, &n, &dir, settings.timeout)? {
            Outcome::Certificate(text) => {
                if settings.dry_run {
                    println!("certified {label} in {} (not uploaded: --dry-run; kept in {})", elapsed(start), dir.display());
                    continue;
                }
                // Someone else may have certified it while this one ran.
                let status = client.status(candidate.fid)?;
                if status != "PRP" {
                    println!("certified {label} in {}, but it is now {status}; not uploaded", elapsed(start));
                } else {
                    client.ensure_quota(settings.max_quota)?;
                    client.upload_certificate(&text)?;
                    uploaded += 1;
                    println!("certified {label} in {} and uploaded ({} kB)", elapsed(start), text.len() / 1000);
                }
                let _ = fs::remove_dir_all(&dir);
            }
            Outcome::TimedOut => {
                failed += 1;
                println!("gave up on {label} after {}", elapsed(start));
                let _ = fs::remove_dir_all(&dir);
            }
            Outcome::Failed(reason) => {
                failed += 1;
                println!("could not certify {label}: {reason} (log kept in {})", dir.display());
            }
        }
    }
    let plural = if uploaded == 1 { "" } else { "s" };
    eprintln!("uploaded {uploaded} certificate{plural}, {failed} not certified");
    Ok(())
}

/// A Fisher-Yates shuffle seeded from the clock: enough to spread workers
/// apart, and no new dependency.
fn shuffle<T>(items: &mut [T]) {
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x9e37_79b9_7f4a_7c15, |d| d.as_nanos() as u64)
        | 1;
    for i in (1..items.len()).rev() {
        // xorshift64
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        items.swap(i, (state % (i as u64 + 1)) as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "[PRIMO - Primality Certificate]\nFormat=4\nTestCount=1\n\n[Comments]\nN=0x5\n\n[Candidate]\n";

    #[test]
    fn checks_the_certificate_names_the_number() {
        let n = BigUint::from(0x29du32);
        assert!(check_primo_candidate(&format!("{HEADER}N=0x29d\n\n[1]\nS=0x1\n"), &n).is_ok());
        // An N= outside [Candidate] does not count, and a different N fails.
        assert!(check_primo_candidate(&format!("{HEADER}N=0x29f\n"), &n).is_err());
        assert!(check_primo_candidate("[PRIMO - Primality Certificate]\n[Comments]\nN=0x29d\n", &n).is_err());
    }

    #[test]
    fn shuffle_keeps_every_item() {
        let mut items: Vec<u32> = (0..100).collect();
        shuffle(&mut items);
        let mut sorted = items.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..100).collect::<Vec<_>>());
        assert_ne!(items, sorted, "100 items shuffled into their original order");
    }

    #[test]
    fn a_missing_program_is_an_error_not_a_failure() {
        let dir = std::env::temp_dir().join(format!("factordb-certify-{}", std::process::id()));
        let result = certify(Generator::Cm, Path::new("/nonexistent/ecpp"), &BigUint::from(7u32), &dir, Duration::from_secs(5));
        assert!(result.is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
