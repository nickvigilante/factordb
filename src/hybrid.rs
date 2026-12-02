//! The two factoring methods, with an occasional cross-check.
//!
//! Most composites in factordb have a factor small enough that GMP-ECM finds
//! it in well under a second, while the sieve would need several seconds for
//! the whole number. The rest are balanced, where ECM can run for minutes and
//! the sieve's cost depends only on their size. The hybrid method gives ECM a
//! short budget and lets the sieve finish whatever is left; the rusqsieve
//! method uses rusqsieve alone, trading speed on easy numbers for needing no
//! external program.
//!
//! Every `check_every`-th number is also factored from scratch by the other
//! method, as a canary: both results are verified, so they can only differ if
//! one of the two methods has a bug.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use num_bigint::BigUint;

use crate::ecm::{self, Factorization};
use crate::pipeline::Found;
use crate::siqs::{self, Curves, EcmBudget};
use crate::state::{CrossCheck, Verdict};
use crate::tuning;

/// How a number is factored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Method {
    /// A short GMP-ECM pass, then rusqsieve's sieve on what is left.
    Hybrid,
    /// rusqsieve alone, with its own trial division, Pollard rho, ECM and
    /// sieve. Needs no external program.
    Rusqsieve,
}

impl Method {
    /// The name recorded in the results database.
    pub fn name(self) -> &'static str {
        match self {
            Method::Hybrid => "hybrid",
            Method::Rusqsieve => "rusqsieve",
        }
    }

    /// The method a sampled number is checked against.
    fn other(self) -> Self {
        match self {
            Method::Hybrid => Method::Rusqsieve,
            Method::Rusqsieve => Method::Hybrid,
        }
    }
}

/// How long the hybrid engine's GMP-ECM pass may run before the sieve.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EcmTime {
    Fixed(Duration),
    /// This share of the sieve's predicted time for a number of that size, on
    /// a machine `slowdown` times slower than the one the model was fitted on.
    Auto { fraction: f64, slowdown: f64 },
}

impl EcmTime {
    pub fn for_number(self, n: &BigUint) -> Duration {
        match self {
            EcmTime::Fixed(time) => time,
            EcmTime::Auto { fraction, slowdown } => {
                tuning::ecm_time(n.to_string().len() as u32, fraction, slowdown)
            }
        }
    }
}

/// How much of rusqsieve's own ECM the rusqsieve method runs before its sieve.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RsqBudget {
    Fixed(EcmBudget),
    /// Search to this ratio of the number's digits, with the standard B1 and
    /// curve count for that factor size.
    Auto { ratio: f64 },
}

/// The ratio a sweep at 60, 70 and 80 digits found fastest.
pub const DEFAULT_RSQ_RATIO: f64 = 0.27;

impl RsqBudget {
    pub fn for_number(self, n: &BigUint) -> EcmBudget {
        match self {
            RsqBudget::Fixed(budget) => budget,
            RsqBudget::Auto { ratio } => {
                let (b1, curves) = tuning::budget_for(tuning::target_factor_digits(n.to_string().len() as u32, ratio));
                EcmBudget::new(b1, curves).expect("the standard levels are all above zero")
            }
        }
    }
}

pub struct Hybrid {
    pub method: Method,
    pub ecm: PathBuf,
    pub ecm_budget: EcmTime,
    /// Cross-check one number in this many; 0 turns the check off.
    pub check_every: u64,
    /// The cross-check's own time limit, separate from the number's.
    pub check_timeout: Duration,
    pub rsq_budget: RsqBudget,
    jobs: AtomicU64,
}

impl Hybrid {
    pub fn new(method: Method, ecm: PathBuf, ecm_budget: EcmTime, check_every: u64, check_timeout: Duration) -> Self {
        Self {
            method,
            ecm,
            ecm_budget,
            check_every,
            check_timeout,
            rsq_budget: RsqBudget::Auto { ratio: DEFAULT_RSQ_RATIO },
            jobs: AtomicU64::new(0),
        }
    }

    pub fn with_rsq_budget(mut self, budget: RsqBudget) -> Self {
        self.rsq_budget = budget;
        self
    }

    pub fn factor(&self, n: &BigUint, deadline: Instant) -> Result<Found> {
        let mut factorization = self.factor_with(self.method, n, deadline)?;
        let check = if self.sampled() {
            let start = Instant::now();
            let other = self.factor_with(self.method.other(), n, start + self.check_timeout)?;
            Some(settle(n, &mut factorization, other, start.elapsed().as_secs_f64()))
        } else {
            None
        };
        Ok(Found { factorization, check })
    }

    pub fn factor_with(&self, method: Method, n: &BigUint, deadline: Instant) -> Result<Factorization> {
        if method == Method::Rusqsieve {
            return Ok(siqs::factor(n, deadline, Curves::Budget(self.rsq_budget.for_number(n))));
        }
        let ecm_deadline = Instant::now().checked_add(self.ecm_budget.for_number(n)).map_or(deadline, |t| t.min(deadline));
        let after_ecm = ecm::factor(&self.ecm, n, ecm_deadline)?;
        let mut factorization = Factorization { primes: after_ecm.primes, composites: vec![] };
        for composite in after_ecm.composites {
            // GMP-ECM already looked for small factors, so rusqsieve's own ECM is skipped.
            let part = siqs::factor(&composite, deadline, Curves::Off);
            factorization.primes.extend(part.primes);
            factorization.composites.extend(part.composites);
        }
        factorization.primes.sort();
        factorization.composites.sort();
        Ok(factorization)
    }

    fn sampled(&self) -> bool {
        self.check_every > 0 && self.jobs.fetch_add(1, Ordering::Relaxed) % self.check_every == self.check_every - 1
    }
}

/// Compares a cross-check with the main result. When the main result stopped
/// short and the check finished, the check's result replaces it.
fn settle(n: &BigUint, main: &mut Factorization, other: Factorization, seconds: f64) -> CrossCheck {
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
        // The rusqsieve method needs no GMP-ECM binary, so this runs anywhere.
        let engine =
            Hybrid::new(Method::Rusqsieve, PathBuf::from("ecm"), EcmTime::Fixed(Duration::ZERO), 0, Duration::ZERO);
        let other = engine.factor_with(Method::Rusqsieve, &n, Instant::now() + Duration::from_secs(30)).unwrap();
        let check = settle(&n, &mut main, other, 0.0);
        assert_eq!(check.verdict, Verdict::Inconclusive);
        assert_eq!(main.primes, vec![big("100000000000031"), big("100000000000067")]);
    }

    #[test]
    fn samples_every_nth_number() {
        let new = |every| {
            Hybrid::new(Method::Hybrid, PathBuf::from("ecm"), EcmTime::Fixed(Duration::ZERO), every, Duration::ZERO)
        };
        let hybrid = new(3);
        let picks: Vec<bool> = (0..6).map(|_| hybrid.sampled()).collect();
        assert_eq!(picks, [false, false, true, false, false, true]);
        let never = new(0);
        assert!(!(0..5).any(|_| never.sampled()));
    }
}
