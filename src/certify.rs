//! Proves probable primes with an external ECPP program and uploads the
//! primality certificates to factordb.
//!
//! factordb proves numbers under 300 digits itself and declines certificates
//! for them; above that, a PRP stays a PRP until someone uploads a certificate.
//! The certificates are uploaded in Primo's text format, which factordb's
//! verifier reads whichever program wrote it.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use num_bigint::BigUint;
use wait_timeout::ChildExt;

use crate::client::{Client, UncertifiedPrp};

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
    let log = fs::File::create(&log_path).with_context(|| format!("could not create {}", log_path.display()))?;
    // -c checks the certificate before it is uploaded: cheap next to proving
    // it, and it keeps broken certificates off factordb's verifier.
    let mut child = Command::new(program)
        .arg("-n")
        .arg(n.to_string())
        .arg("-f")
        .arg(&cert)
        .arg("-c")
        .stdin(Stdio::null())
        .stdout(log.try_clone().with_context(|| format!("could not reopen {}", log_path.display()))?)
        .stderr(log)
        .spawn()
        .with_context(|| format!("could not start {}", program.display()))?;
    let waiting = || format!("could not wait for {}", program.display());
    let Some(status) = child.wait_timeout(timeout).with_context(waiting)? else {
        child.kill().with_context(|| format!("could not stop {}", program.display()))?;
        child.wait().with_context(waiting)?;
        return Ok(Outcome::TimedOut);
    };
    let primo = cert.with_extension("primo");
    if !status.success() || !primo.is_file() {
        let tail = fs::read_to_string(&log_path).unwrap_or_default();
        let tail: Vec<&str> = tail.lines().rev().take(5).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Ok(Outcome::Failed(format!("{} exited with {status}: {}", program.display(), tail.join(" | "))));
    }
    let text = fs::read_to_string(&primo).with_context(|| format!("could not read {}", primo.display()))?;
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

/// The directory one attempt works in, named for the number plus a suffix of
/// its own: replicas can share `base` and, rarely, pick the same number, and
/// two `ecpp` runs in one directory would overwrite each other's files.
fn work_dir(base: &Path, id: u64) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    base.join(format!("{id}-{:x}", nanos ^ u128::from(std::process::id())))
}

/// Removes attempt directories under `base` whose newest file is older than
/// `age`, returning how many went. Directories are kept when an attempt fails
/// (for its log) or with --dry-run (for the certificate), and left behind
/// when a run is killed mid-proof; nothing else removes them.
///
/// Other replicas may share `base`, so age is the only safe test of a
/// directory being abandoned: `age` must exceed the per-number timeout, which
/// bounds how long a live attempt can go without finishing.
fn remove_stale(base: &Path, age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(base) else { return 0 };
    let cutoff = SystemTime::now().checked_sub(age).unwrap_or(UNIX_EPOCH);
    let mut removed = 0;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if newest_change(&dir).is_some_and(|t| t < cutoff) && fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The latest modification time of `dir` and the files directly in it.
fn newest_change(dir: &Path) -> Option<SystemTime> {
    let own = fs::metadata(dir).and_then(|m| m.modified()).ok()?;
    let files = fs::read_dir(dir).ok()?.flatten().filter_map(|e| e.metadata().and_then(|m| m.modified()).ok());
    Some(files.fold(own, SystemTime::max))
}

/// How long abandoned attempt directories are kept past the per-number
/// timeout: a day to read a failed attempt's log.
const KEEP_FAILED: Duration = Duration::from_secs(24 * 3600);

/// For a log line: how long an attempt took.
pub fn elapsed(start: Instant) -> String {
    elapsed_secs(start.elapsed().as_secs_f64())
}

fn elapsed_secs(secs: f64) -> String {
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
/// so up to this many are fetched and a few picked from them at random: the
/// larger the pool, the less often several workers (or several replicas of
/// this one) prove the same number. 500 PRPs of 1500 digits are about 650 kB.
const MAX_POOL: u64 = 500;

/// Numbers taken from one pool before fetching a fresh one. Proving takes
/// minutes to hours each, and meanwhile others certify numbers in the pool, so
/// a long run refetches rather than working through a stale list.
const TAKE_PER_POOL: usize = 5;

/// The numbers to try next: those in `pool` not yet tried, shuffled, at most
/// `take` of them.
fn pick(mut pool: Vec<UncertifiedPrp>, tried: &HashSet<u64>, take: usize) -> Vec<UncertifiedPrp> {
    pool.retain(|c| !tried.contains(&c.fid));
    shuffle(&mut pool);
    pool.truncate(take);
    pool
}

#[derive(Default)]
struct Tally {
    uploaded: u64,
    failed: u64,
    skipped: u64,
}

pub fn run(client: &mut Client, settings: &Settings) -> Result<()> {
    eprintln!(
        "certifying up to {} PRPs from {} digits up with {:?}, at most {} each",
        settings.count,
        settings.min_digits,
        settings.generator,
        elapsed_secs(settings.timeout.as_secs_f64())
    );
    let mut tried = HashSet::new();
    let mut tally = Tally::default();
    while (tried.len() as u64) < settings.count {
        // At every refetch, not only at startup: a long run leaves failed
        // attempts behind too.
        let removed = remove_stale(&settings.work_dir, settings.timeout + KEEP_FAILED);
        if removed > 0 {
            let plural = if removed == 1 { "y" } else { "ies" };
            eprintln!("removed {removed} attempt director{plural} untouched for a day past --max-hours");
        }
        let remaining = settings.count - tried.len() as u64;
        let pool_size = remaining.saturating_mul(10).clamp(20, MAX_POOL) as u32;
        let pool = client.uncertified_prps(settings.min_digits, pool_size)?;
        let fetched = pool.len();
        let batch = pick(pool, &tried, TAKE_PER_POOL.min(remaining as usize));
        if batch.is_empty() {
            match fetched {
                0 => eprintln!("no uncertified PRPs from {} digits up", settings.min_digits),
                n => eprintln!("all {n} uncertified PRPs from {} digits up were tried in this run", settings.min_digits),
            }
            break;
        }
        for candidate in batch {
            tried.insert(candidate.fid);
            attempt(client, settings, &candidate, &mut tally)?;
        }
    }
    let plural = if tally.uploaded == 1 { "" } else { "s" };
    eprintln!(
        "uploaded {} certificate{plural}, {} not certified, {} skipped as already proven",
        tally.uploaded, tally.failed, tally.skipped
    );
    Ok(())
}

fn attempt(client: &mut Client, settings: &Settings, candidate: &UncertifiedPrp, tally: &mut Tally) -> Result<()> {
    let label = format!("id {} ({} digits)", candidate.fid, candidate.digits);
    // The pool may be an hour old by now: skip numbers proven since, before
    // spending the proof on them rather than after.
    let status = client.status(candidate.fid)?;
    if status != "PRP" {
        tally.skipped += 1;
        println!("skipped {label}: it is now {status}");
        return Ok(());
    }
    let n = BigUint::parse_bytes(candidate.hex.as_bytes(), 16).with_context(|| format!("{label}: unreadable value"))?;
    // Wait out a spent budget now, while waiting costs no work, rather than
    // only after the proof.
    if !settings.dry_run {
        client.wait_for_quota(settings.max_quota)?;
    }
    let dir = work_dir(&settings.work_dir, candidate.fid);
    let start = Instant::now();
    match certify(settings.generator, &settings.program, &n, &dir, settings.timeout)? {
        Outcome::Certificate(text) => {
            if settings.dry_run {
                println!("certified {label} in {} (not uploaded: --dry-run; kept in {})", elapsed(start), dir.display());
                return Ok(());
            }
            // The proof took minutes: if a budget filled up meanwhile, wait for
            // it to reset rather than stop and lose the certificate.
            client.wait_for_quota(settings.max_quota)?;
            // Someone else may have certified it while this one ran.
            let status = client.status(candidate.fid)?;
            if status != "PRP" {
                tally.skipped += 1;
                println!("certified {label} in {}, but it is now {status}; not uploaded", elapsed(start));
            } else {
                client.upload_certificate(&text)?;
                tally.uploaded += 1;
                println!("certified {label} in {} and uploaded ({} kB)", elapsed(start), text.len() / 1000);
            }
            let _ = fs::remove_dir_all(&dir);
        }
        Outcome::TimedOut => {
            tally.failed += 1;
            println!("gave up on {label} after {}", elapsed(start));
            let _ = fs::remove_dir_all(&dir);
        }
        Outcome::Failed(reason) => {
            tally.failed += 1;
            println!("could not certify {label}: {reason} (log kept in {})", dir.display());
        }
    }
    Ok(())
}

/// A Fisher-Yates shuffle seeded from the clock: enough to spread workers
/// apart, and no new dependency.
fn shuffle<T>(items: &mut [T]) {
    let mut state = SystemTime::now()
        .duration_since(UNIX_EPOCH)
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
    fn pick_skips_tried_numbers_and_takes_at_most_the_limit() {
        let prp = |fid| UncertifiedPrp { fid, digits: 1500, hex: String::new() };
        let tried: HashSet<u64> = [1, 2, 3].into();
        let picked = pick((1..=10).map(prp).collect(), &tried, 5);
        assert_eq!(picked.len(), 5);
        assert!(picked.iter().all(|c| c.fid > 3));
        // Fewer untried than the limit: all of them; none untried: nothing.
        assert_eq!(pick((1..=4).map(prp).collect(), &tried, 5).len(), 1);
        assert!(pick((1..=3).map(prp).collect(), &tried, 5).is_empty());
    }

    #[test]
    fn attempts_at_the_same_number_get_their_own_directories() {
        let base = Path::new("/state/certify");
        let (a, b) = (work_dir(base, 42), work_dir(base, 42));
        assert_ne!(a, b);
        assert!(a.starts_with(base) && a.file_name().unwrap().to_str().unwrap().starts_with("42-"));
    }

    #[test]
    fn removes_only_directories_untouched_for_longer_than_the_age() {
        let base = std::env::temp_dir().join(format!("factordb-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let three_days_ago = SystemTime::now() - Duration::from_secs(3 * 24 * 3600);
        // name, file time, directory time
        let cases = [
            ("abandoned", three_days_ago, three_days_ago),
            ("fresh", SystemTime::now(), SystemTime::now()),
            // A live ecpp writing a new file into an old directory.
            ("still-writing", SystemTime::now(), three_days_ago),
        ];
        for (name, file_time, dir_time) in cases {
            let dir = base.join(name);
            fs::create_dir_all(&dir).unwrap();
            let file = fs::File::create(dir.join("ecpp.log")).unwrap();
            file.set_modified(file_time).unwrap();
            fs::File::open(&dir).unwrap().set_modified(dir_time).unwrap();
        }
        // A stray file in the base is not an attempt and is left alone.
        fs::write(base.join("note"), "").unwrap();

        assert_eq!(remove_stale(&base, Duration::from_secs(26 * 3600)), 1);
        assert!(!base.join("abandoned").exists());
        assert!(base.join("fresh").exists() && base.join("still-writing").exists() && base.join("note").exists());
        // A missing base is nothing to clean.
        assert_eq!(remove_stale(&base.join("missing"), Duration::ZERO), 0);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_missing_program_is_an_error_not_a_failure() {
        let dir = std::env::temp_dir().join(format!("factordb-certify-{}", std::process::id()));
        let result = certify(Generator::Cm, Path::new("/nonexistent/ecpp"), &BigUint::from(7u32), &dir, Duration::from_secs(5));
        assert!(result.is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
