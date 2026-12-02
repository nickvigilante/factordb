//! A short GMP-ECM pass, then the sieve, with an occasional cross-check.
//!
//! Most composites in factordb have a factor small enough that ECM finds it
//! in well under a second, while the sieve would need several seconds for the
//! whole number. The rest are balanced, where ECM can run for minutes and the
//! sieve's cost depends only on their size. So ECM gets a short budget and the
//! sieve finishes whatever is left.
//!
//! Every `check_every`-th number is also factored from scratch by rusqsieve
//! alone, as a canary: both results are verified, so they can only differ if
//! one of the two methods has a bug.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use num_bigint::BigUint;

use crate::ecm::{self, Factorization};
use crate::pipeline::Found;
use crate::siqs;
use crate::state::{CrossCheck, Verdict};

/// The name recorded in the results log for numbers this engine worked on.
pub const NAME: &str = "hybrid";

pub struct Hybrid {
    pub ecm: PathBuf,
    pub ecm_budget: Duration,
    /// Cross-check one number in this many; 0 turns the check off.
    pub check_every: u64,
    /// The cross-check's own time limit, separate from the number's.
    pub check_timeout: Duration,
    jobs: AtomicU64,
}

impl Hybrid {
    pub fn new(ecm: PathBuf, ecm_budget: Duration, check_every: u64, check_timeout: Duration) -> Self {
        Self { ecm, ecm_budget, check_every, check_timeout, jobs: AtomicU64::new(0) }
    }

    pub fn factor(&self, n: &BigUint, deadline: Instant) -> Result<Found> {
        let ecm_deadline = deadline.min(Instant::now() + self.ecm_budget);
        let after_ecm = ecm::factor(&self.ecm, n, ecm_deadline)?;
        let mut factorization = Factorization { primes: after_ecm.primes, composites: vec![] };
        for composite in after_ecm.composites {
            let part = siqs::factor(&composite, deadline, false);
            factorization.primes.extend(part.primes);
            factorization.composites.extend(part.composites);
        }
        factorization.primes.sort();
        factorization.composites.sort();

        let check = self.sampled().then(|| cross_check(n, &mut factorization, self.check_timeout));
        Ok(Found { factorization, check })
    }

    fn sampled(&self) -> bool {
        self.check_every > 0 && self.jobs.fetch_add(1, Ordering::Relaxed) % self.check_every == self.check_every - 1
    }
}

/// Factors `n` again with rusqsieve alone and compares. When the main result
/// stopped short and the check finished, the check's result replaces it.
fn cross_check(n: &BigUint, main: &mut Factorization, timeout: Duration) -> CrossCheck {
    let start = Instant::now();
    let other = siqs::factor(n, start + timeout, true);
    let seconds = start.elapsed().as_secs_f64();
    let verdict = compare(n, main, &other);
    let factors = other.primes.iter().chain(&other.composites).map(ToString::to_string).collect();
    if verdict == Verdict::Inconclusive && !main.composites.is_empty() && other.composites.is_empty() {
        *main = other;
    }
    CrossCheck { verdict, seconds, factors }
}

pub fn compare(n: &BigUint, a: &Factorization, b: &Factorization) -> Verdict {
    if !multiplies_to(n, a) || !multiplies_to(n, b) {
        Verdict::Disagreed
    } else if !a.composites.is_empty() || !b.composites.is_empty() {
        Verdict::Inconclusive
    } else if a.primes == b.primes {
        Verdict::Agreed
    } else {
        Verdict::Disagreed
    }
}

fn multiplies_to(n: &BigUint, f: &Factorization) -> bool {
    f.primes.iter().chain(&f.composites).product::<BigUint>() == *n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn big(s: &str) -> BigUint {
        s.parse().unwrap()
    }

    fn full(primes: &[u32]) -> Factorization {
        Factorization { primes: primes.iter().map(|&p| BigUint::from(p)).collect(), composites: vec![] }
    }

    #[test]
    fn compare_verdicts() {
        let n = big("1001");
        assert_eq!(compare(&n, &full(&[7, 11, 13]), &full(&[7, 11, 13])), Verdict::Agreed);
        let partial = Factorization { primes: vec![big("7")], composites: vec![big("143")] };
        assert_eq!(compare(&n, &partial, &full(&[7, 11, 13])), Verdict::Inconclusive);
        // 1001 = 7 * 143, with 143 wrongly called prime.
        let wrong = Factorization { primes: vec![big("7"), big("143")], composites: vec![] };
        assert_eq!(compare(&n, &wrong, &full(&[7, 11, 13])), Verdict::Disagreed);
        assert_eq!(compare(&n, &full(&[7, 11]), &full(&[7, 11, 13])), Verdict::Disagreed);
    }

    #[test]
    fn check_completes_a_partial_result() {
        let n = big("100000000000031") * big("100000000000067");
        let mut main = Factorization { primes: vec![], composites: vec![n.clone()] };
        let check = cross_check(&n, &mut main, Duration::from_secs(30));
        assert_eq!(check.verdict, Verdict::Inconclusive);
        assert_eq!(main.primes, vec![big("100000000000031"), big("100000000000067")]);
    }

    #[test]
    fn samples_every_nth_number() {
        let hybrid = Hybrid::new(PathBuf::from("ecm"), Duration::ZERO, 3, Duration::ZERO);
        let picks: Vec<bool> = (0..6).map(|_| hybrid.sampled()).collect();
        assert_eq!(picks, [false, false, true, false, false, true]);
        let never = Hybrid::new(PathBuf::from("ecm"), Duration::ZERO, 0, Duration::ZERO);
        assert!(!(0..5).any(|_| never.sampled()));
    }
}
