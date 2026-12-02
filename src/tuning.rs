//! How much ECM to run before the sieve, chosen from the size of the number.
//!
//! The sieve's cost depends only on the number's size and grows about eightfold
//! every 10 digits, while ECM's cost depends on the factor it is looking for.
//! So the right amount of ECM rises with the number: little in front of a
//! 2-second sieve, much more in front of a 3-minute one.

use std::time::Duration;

/// Single-thread sieve seconds at `REFERENCE_DIGITS`, and the growth rate per
/// digit, fitted to rusqsieve on an Apple M3 Pro: 2 s at 60 digits, 17.5 s at
/// 70, 168 s at 80 and 960 s at 90.
const REFERENCE_DIGITS: f64 = 70.0;
const REFERENCE_SECS: f64 = 17.5;
const GROWTH_PER_DIGIT: f64 = 0.206;

/// Below this many digits, trial division and Pollard rho find a factor before
/// ECM matters, so smaller ECM targets are not considered.
const MIN_TARGET: u32 = 10;

/// Predicted single-thread seconds for the sieve to factor a number of this size.
pub fn sieve_secs(digits: u32) -> f64 {
    REFERENCE_SECS * (GROWTH_PER_DIGIT * (f64::from(digits) - REFERENCE_DIGITS)).exp()
}

/// Longest ECM pass `ecm_time` returns. The prediction overflows to infinity
/// for numbers of about 1,500 digits, and the caller adds this to `Instant::now()`,
/// so it must stay finite and modest; the per-number timeout cuts it anyway.
const MAX_ECM_SECS: f64 = 86_400.0;

/// A share of the predicted sieve time, for the hybrid engine's GMP-ECM pass.
/// ECM stops early when it fully factors the number.
pub fn ecm_time(digits: u32, fraction: f64) -> Duration {
    let secs = sieve_secs(digits) * fraction;
    // NaN fails both comparisons in `clamp`'s ordering, so it is handled first.
    Duration::from_secs_f64(if secs.is_nan() { 0.0 } else { secs.clamp(0.0, MAX_ECM_SECS) })
}

/// Numbers of one size whose hardest factor had one size, and their mean time.
/// The hardest factor is the second-largest prime: once ECM has found it, what
/// is left is prime and the number is done.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FactorClass {
    /// 0 when the number was not fully factored.
    pub hardest_digits: u32,
    pub count: u64,
    pub mean_secs: f64,
}

/// The ECM target, in factor digits, that would have made these numbers fastest
/// on average, and that average. Target 0 means no ECM.
///
/// Numbers whose hardest factor is at most the target cost what they took.
/// Every other number pays for ECM up to the target, estimated as the slowest
/// class ECM finished at or below it, and then the predicted sieve time. This is
/// rough while counts are small, and assumes the recorded times came from runs
/// that tried ECM first.
pub fn best_target(digits: u32, classes: &[FactorClass]) -> Option<(u32, f64)> {
    let total: u64 = classes.iter().map(|c| c.count).sum();
    if total == 0 {
        return None;
    }
    let sieve = sieve_secs(digits);
    let mut targets: Vec<u32> = classes
        .iter()
        .map(|c| c.hardest_digits.max(MIN_TARGET))
        .filter(|&s| s <= digits / 2)
        .collect();
    targets.push(0);
    targets.sort_unstable();
    targets.dedup();
    targets
        .into_iter()
        .map(|target| {
            let found = |c: &FactorClass| target > 0 && c.hardest_digits > 0 && c.hardest_digits <= target;
            let ecm_cost = classes.iter().filter(|c| found(c)).map(|c| c.mean_secs).fold(0.0, f64::max);
            let secs: f64 = classes
                .iter()
                .map(|c| {
                    let each = if found(c) { c.mean_secs } else { ecm_cost + sieve };
                    each * c.count as f64
                })
                .sum();
            (target, secs / total as f64)
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(hardest_digits: u32, count: u64, mean_secs: f64) -> FactorClass {
        FactorClass { hardest_digits, count, mean_secs }
    }

    #[test]
    fn best_target_skips_ecm_when_factors_are_balanced() {
        assert_eq!(best_target(70, &[class(35, 10, 20.0)]).unwrap().0, 0);
        assert_eq!(best_target(70, &[]), None);
    }

    #[test]
    fn best_target_stops_where_ecm_gets_dearer_than_the_sieve() {
        // The shape of 104 past 70-digit runs: cheap up to 25 digits, slower
        // than the sieve beyond.
        let classes = [
            class(8, 15, 0.06),
            class(13, 19, 0.07),
            class(18, 27, 0.4),
            class(23, 23, 2.6),
            class(28, 14, 21.0),
            class(0, 6, 60.0),
        ];
        let (target, secs) = best_target(70, &classes).unwrap();
        assert_eq!(target, 23);
        assert!(secs < sieve_secs(70) / 2.0, "{secs}");
    }

    #[test]
    fn sieve_model_matches_its_calibration() {
        for (digits, measured) in [(60, 2.0), (70, 17.5), (80, 168.0), (90, 960.0)] {
            let ratio = sieve_secs(digits) / measured;
            assert!((0.6..1.6).contains(&ratio), "{digits} digits: model {} vs {measured}", sieve_secs(digits));
        }
    }

    #[test]
    fn ecm_time_stays_finite_for_any_input() {
        let cap = Duration::from_secs_f64(MAX_ECM_SECS);
        assert_eq!(ecm_time(5_000, 0.3), cap);
        assert_eq!(ecm_time(u32::MAX, 0.3), cap);
        assert_eq!(ecm_time(70, f64::INFINITY), cap);
        assert_eq!(ecm_time(70, f64::NAN), Duration::ZERO);
        assert_eq!(ecm_time(70, -1.0), Duration::ZERO);
    }

    #[test]
    fn ecm_time_rises_with_size() {
        let at = |d| ecm_time(d, 0.3).as_secs_f64();
        assert!(at(60) < 1.0 && at(70) > 4.0 && at(80) > 40.0, "{} {} {}", at(60), at(70), at(80));
    }
}
