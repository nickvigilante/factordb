use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result};
use num_bigint::BigUint;
use wait_timeout::ChildExt;

use crate::arith::{is_probable_prime, is_proper_divisor};

/// (B1, curves) pairs from the GMP-ECM README, each giving a good chance of
/// finding a factor of about 15, 20, ..., 50 digits.
const LEVELS: [(u64, u32); 8] = [
    (2_000, 25),
    (11_000, 90),
    (50_000, 300),
    (250_000, 700),
    (1_000_000, 1_800),
    (3_000_000, 5_100),
    (11_000_000, 10_600),
    (43_000_000, 19_300),
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Factorization {
    pub primes: Vec<BigUint>,
    pub composites: Vec<BigUint>,
}

impl Factorization {
    /// Every factor worth reporting: the input itself never counts.
    pub fn reportable(&self, n: &BigUint) -> Vec<BigUint> {
        let mut all: Vec<BigUint> = self
            .primes
            .iter()
            .chain(&self.composites)
            .filter(|f| *f != n)
            .cloned()
            .collect();
        all.sort();
        all.dedup();
        all
    }
}

/// Splits `n` as far as possible before `deadline`, recursing into every
/// factor ECM returns, since a returned factor may itself be composite.
pub fn factor(ecm: &Path, n: &BigUint, deadline: Instant) -> Result<Factorization> {
    let mut result = Factorization::default();
    let mut pending = vec![n.clone()];
    while let Some(c) = pending.pop() {
        if is_probable_prime(&c) {
            result.primes.push(c);
            continue;
        }
        match find_factor(ecm, &c, deadline)? {
            Some(f) => {
                pending.push(&c / &f);
                pending.push(f);
            }
            None => result.composites.push(c),
        }
    }
    result.primes.sort();
    result.composites.sort();
    Ok(result)
}

/// GMP-ECM's exit status when a curve found every prime factor at once.
const EXIT_INPUT_FOUND: i32 = 8;

const TRIAL_DIVISION_LIMIT: u32 = 10_000;

#[derive(Debug, PartialEq, Eq)]
enum Attempt {
    Factor(BigUint),
    Nothing,
    WholeNumber,
    TimedOut,
}

/// Bounds for a schedule position. Negative positions sit below the table,
/// for numbers whose factors are all so small that the table's bounds find
/// them together.
fn level_params(level: i32) -> (u64, u32) {
    if level >= 0 {
        LEVELS[(level as usize).min(LEVELS.len() - 1)]
    } else {
        ((LEVELS[0].0 >> (2 * level.unsigned_abs())).max(10), LEVELS[0].1)
    }
}

/// A small prime factor of `n` below the trial-division limit, if any.
fn trial_factor(n: &BigUint) -> Option<BigUint> {
    (2..TRIAL_DIVISION_LIMIT)
        .map(BigUint::from)
        .find(|d| is_proper_divisor(d, n))
}

fn find_factor(ecm: &Path, n: &BigUint, deadline: Instant) -> Result<Option<BigUint>> {
    if let Some(f) = trial_factor(n) {
        return Ok(Some(f));
    }
    let mut level = 0i32;
    loop {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let (b1, curves) = level_params(level);
        match run_ecm(ecm, n, b1, curves, deadline)? {
            Attempt::Factor(f) => return Ok(Some(f)),
            Attempt::TimedOut => return Ok(None),
            Attempt::Nothing => level = (level + 1).min(LEVELS.len() as i32 - 1),
            // A larger bound would only make this more likely, so step down.
            Attempt::WholeNumber => level = (level - 1).max(-8),
        }
    }
}

fn run_ecm(ecm: &Path, n: &BigUint, b1: u64, curves: u32, deadline: Instant) -> Result<Attempt> {
    let mut child = Command::new(ecm)
        .args(["-q", "-one", "-c", &curves.to_string(), &b1.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("could not start {}", ecm.display()))?;

    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(format!("{n}\n").as_bytes())?;

    let remaining = deadline.saturating_duration_since(Instant::now());
    let Some(status) = child.wait_timeout(remaining)? else {
        child.kill()?;
        child.wait()?;
        return Ok(Attempt::TimedOut);
    };

    let mut output = String::new();
    child
        .stdout
        .take()
        .expect("stdout is piped")
        .read_to_string(&mut output)?;
    Ok(match parse_factor(&output, n) {
        Some(f) => Attempt::Factor(f),
        None if status.code() == Some(EXIT_INPUT_FOUND) => Attempt::WholeNumber,
        None => Attempt::Nothing,
    })
}

/// ECM's exit code and output layout vary with what it found, but in every
/// case any proper divisor of `n` in its output is a factor.
fn parse_factor(output: &str, n: &BigUint) -> Option<BigUint> {
    output
        .split_whitespace()
        .filter_map(|token| token.parse::<BigUint>().ok())
        .filter(|f| is_proper_divisor(f, n))
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn big(s: &str) -> BigUint {
        s.parse().unwrap()
    }

    #[test]
    fn parses_found_factor() {
        let n = big("1000000016000000063");
        assert_eq!(parse_factor("1000000007 1000000009\n", &n), Some(big("1000000007")));
    }

    #[test]
    fn ignores_echoed_input_and_expressions() {
        let n = big("1000000016000000063");
        assert_eq!(parse_factor("1000000016000000063\n", &n), None);
        assert_eq!(parse_factor("1000000007*1000000009\n", &n), None);
        assert_eq!(parse_factor("", &n), None);
    }

    #[test]
    fn reportable_excludes_input() {
        let n = big("91");
        let f = Factorization { primes: vec![big("7"), big("13")], composites: vec![] };
        assert_eq!(f.reportable(&n), vec![big("7"), big("13")]);
        let none = Factorization { primes: vec![], composites: vec![n.clone()] };
        assert!(none.reportable(&n).is_empty());
    }

    fn ecm_path() -> Option<std::path::PathBuf> {
        std::env::var_os("PATH")?
            .to_str()?
            .split(':')
            .map(|dir| Path::new(dir).join("ecm"))
            .find(|p| p.is_file())
    }

    #[test]
    fn factors_with_real_ecm() {
        let Some(ecm) = ecm_path() else {
            eprintln!("skipping: ecm is not on PATH");
            return;
        };
        // 2^67 - 1 = 193707721 * 761838257287, and a 27-digit prime cofactor
        let n = big("147573952589676412927") * big("618970019642690137449562111");
        let result = factor(&ecm, &n, Instant::now() + Duration::from_secs(30)).unwrap();
        assert_eq!(
            result,
            Factorization {
                primes: vec![big("193707721"), big("761838257287"), big("618970019642690137449562111")],
                composites: vec![],
            }
        );
    }

    #[test]
    fn deadline_in_the_past_leaves_composite() {
        let Some(ecm) = ecm_path() else {
            return;
        };
        let n = big("147573952589676412927");
        let result = factor(&ecm, &n, Instant::now()).unwrap();
        assert_eq!(result.composites, vec![n]);
    }

    #[test]
    fn schedule_steps_below_the_table() {
        assert_eq!(level_params(0), LEVELS[0]);
        assert_eq!(level_params(99), LEVELS[LEVELS.len() - 1]);
        assert_eq!(level_params(-1), (500, 25));
        assert_eq!(level_params(-2), (125, 25));
        assert_eq!(level_params(-8), (10, 25));
    }

    #[test]
    fn trial_division_finds_tiny_factors() {
        assert_eq!(trial_factor(&big("91")), Some(big("7")));
        assert_eq!(trial_factor(&big("1000000016000000063")), None);
    }

    /// Three 7-digit primes: larger bounds tend to find all three on one
    /// curve, so ECM reports the input itself. This took the whole timeout
    /// before the schedule learned to step down.
    #[test]
    fn factors_number_whose_factors_ecm_finds_together() {
        let Some(ecm) = ecm_path() else {
            return;
        };
        let n = big("24607712723920796417");
        let start = Instant::now();
        let result = factor(&ecm, &n, start + Duration::from_secs(30)).unwrap();
        assert!(result.composites.is_empty(), "left {:?}", result.composites);
        assert_eq!(result.primes.len(), 3);
        assert!(start.elapsed() < Duration::from_secs(5), "took {:?}", start.elapsed());
    }
}
