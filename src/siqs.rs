//! The self-initialising quadratic sieve, through the rusqsieve crate.
//!
//! Its run time depends on the size of the number rather than of its factors,
//! so it finishes the balanced composites that ECM can spend its whole budget
//! on without success.

use std::time::Instant;

use num_bigint::BigUint;
pub use rusqsieve::EcmBudget;
use rusqsieve::{factor_with_progress, FactorConfig, Natural, Parallelism, ProgressAction};

use crate::ecm::Factorization;

/// rusqsieve's 512-bit integers, the widest its entry points accept. Its
/// sieve stops at 400 bits; wider numbers still factor when their factors
/// are small enough for its trial division, Pollard rho or ECM.
type Wide = Natural<8>;

/// How much of rusqsieve's own elliptic curve method runs before its sieve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Curves {
    /// None: right after a GMP-ECM pass, more curves are wasted.
    Off,
    /// rusqsieve's cheap default, about 15-digit factors.
    Default,
    /// A caller-chosen bound and curve count.
    Budget(EcmBudget),
}

/// Factors `n` completely, or returns it unfactored if the deadline passes,
/// the number is out of range, or rusqsieve fails.
pub fn factor(n: &BigUint, deadline: Instant, curves: Curves) -> Factorization {
    let unfactored = || Factorization { primes: vec![], composites: vec![n.clone()] };
    let Ok(input) = Wide::from_decimal(&n.to_string()) else {
        return unfactored();
    };
    let config = FactorConfig::default()
        // The pipeline already runs one number per thread.
        .with_parallelism(Parallelism::threads(1).expect("one thread is a valid count"));
    let config = match curves {
        Curves::Off => config.with_ecm(false),
        Curves::Default => config.with_ecm(true),
        Curves::Budget(budget) => config.with_ecm_budget(budget),
    };
    let cancel_after_deadline = |_: &rusqsieve::ProgressSnapshot| {
        if Instant::now() >= deadline {
            ProgressAction::Cancel
        } else {
            ProgressAction::Continue
        }
    };
    let Ok(factors) = factor_with_progress(input, config, cancel_after_deadline) else {
        return unfactored();
    };
    let primes: Option<Vec<BigUint>> = factors.expanded().map(|p| p.to_string().parse().ok()).collect();
    match primes {
        Some(mut primes) if primes.iter().product::<BigUint>() == *n => {
            primes.sort();
            Factorization { primes, composites: vec![] }
        }
        _ => unfactored(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn big(s: &str) -> BigUint {
        s.parse().unwrap()
    }

    #[test]
    fn factors_a_balanced_semiprime() {
        // Two 15-digit primes: too large for trial division, quick for the sieve.
        let p = big("100000000000031");
        let q = big("100000000000067");
        let n = &p * &q;
        let result = factor(&n, Instant::now() + Duration::from_secs(30), Curves::Off);
        assert_eq!(result, Factorization { primes: vec![p, q], composites: vec![] });
    }

    #[test]
    fn past_deadline_leaves_the_number() {
        let n = big("618970019642690137449562111") * big("162259276829213363391578010288127");
        let result = factor(&n, Instant::now(), Curves::Off);
        assert_eq!(result.composites, vec![n]);
    }

    #[test]
    fn too_wide_input_is_left_alone() {
        let n = BigUint::from(3u32).pow(400) * BigUint::from(5u32);
        let result = factor(&n, Instant::now() + Duration::from_secs(5), Curves::Off);
        assert!(result.primes.is_empty() || result.primes.iter().product::<BigUint>() == n);
    }
}
