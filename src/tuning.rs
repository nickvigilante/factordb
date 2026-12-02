//! How much ECM to run before the sieve, chosen from the size of the number.
//!
//! The sieve's cost depends only on the number's size and grows about eightfold
//! every 10 digits, while ECM's cost depends on the factor it is looking for.
//! So the right amount of ECM rises with the number: little in front of a
//! 2-second sieve, much more in front of a 3-minute one.

use std::time::{Duration, Instant};

use num_bigint::BigUint;

use crate::siqs;

/// Single-thread sieve seconds at `REFERENCE_DIGITS`, and the growth rate per
/// digit, fitted to rusqsieve on an Apple M3 Pro: 2 s at 60 digits, 17.5 s at
/// 70, 168 s at 80 and 960 s at 90. Other machines scale these by their
/// `slowdown`, measured by `measure_slowdown`.
const REFERENCE_DIGITS: f64 = 70.0;
const REFERENCE_SECS: f64 = 17.5;
const GROWTH_PER_DIGIT: f64 = 0.206;

/// A balanced 56-digit semiprime (two 28-digit primes), so only the sieve can
/// factor it and the time measures the sieve alone.
const CALIBRATION_NUMBER: &str = "17784468355787141859311673454328047407541130044797456601";
const CALIBRATION_FACTORS: [&str; 2] = ["3973323228590493410099778523", "4475968183966761876253533787"];

/// Median single-thread seconds the sieve took on `CALIBRATION_NUMBER` on the
/// machine the model was fitted on.
const CALIBRATION_REFERENCE_SECS: f64 = 0.40;
const CALIBRATION_RUNS: usize = 3;

/// Slowdowns outside this range mean the measurement went wrong, not that the
/// machine is that fast or slow.
const SLOWDOWN_RANGE: (f64, f64) = (0.1, 20.0);

/// Below this many digits, trial division and Pollard rho find a factor before
/// ECM matters, so smaller ECM targets are not considered.
const MIN_TARGET: u32 = 10;

/// Predicted single-thread seconds for the sieve to factor a number of this
/// size on the reference machine.
pub fn sieve_secs(digits: u32) -> f64 {
    REFERENCE_SECS * (GROWTH_PER_DIGIT * (f64::from(digits) - REFERENCE_DIGITS)).exp()
}

/// How many times slower this machine's sieve is than the reference machine's,
/// from the median of a few timed runs on a fixed number. Call it before the
/// factoring threads start, so it measures one core under the load other
/// programs put on it. `None` if the sieve failed or the result is implausible.
pub fn measure_slowdown() -> Option<f64> {
    let n: BigUint = CALIBRATION_NUMBER.parse().expect("a decimal constant");
    let expected: Vec<BigUint> = CALIBRATION_FACTORS.iter().map(|p| p.parse().expect("a decimal constant")).collect();
    let mut secs = Vec::with_capacity(CALIBRATION_RUNS);
    for _ in 0..CALIBRATION_RUNS {
        let start = Instant::now();
        let result = siqs::factor(&n, start + Duration::from_secs(60), siqs::Curves::Off);
        if result.primes != expected {
            return None;
        }
        secs.push(start.elapsed().as_secs_f64());
    }
    secs.sort_by(f64::total_cmp);
    slowdown_from(secs[secs.len() / 2])
}

fn slowdown_from(median_secs: f64) -> Option<f64> {
    let slowdown = median_secs / CALIBRATION_REFERENCE_SECS;
    (SLOWDOWN_RANGE.0..=SLOWDOWN_RANGE.1).contains(&slowdown).then_some(slowdown)
}

/// Longest ECM pass `ecm_time` returns. The prediction overflows to infinity
/// for numbers of about 1,500 digits, and the caller adds this to `Instant::now()`,
/// so it must stay finite and modest; the per-number timeout cuts it anyway.
const MAX_ECM_SECS: f64 = 86_400.0;

/// A share of the predicted sieve time on a machine `slowdown` times slower
/// than the reference, for the hybrid engine's GMP-ECM pass. ECM slows down by
/// about as much as the sieve, so the same share buys the same search depth.
/// ECM stops early when it fully factors the number.
pub fn ecm_time(digits: u32, fraction: f64, slowdown: f64) -> Duration {
    let secs = sieve_secs(digits) * fraction * slowdown;
    // NaN fails both comparisons in `clamp`'s ordering, so it is handled first.
    Duration::from_secs_f64(if secs.is_nan() { 0.0 } else { secs.clamp(0.0, MAX_ECM_SECS) })
}

/// For the rusqsieve engine, the factor size in digits that its own ECM should
/// search to: `ratio` times the number's digits. The usual rule is about 0.3;
/// rusqsieve's curves are slower than GMP-ECM's, and a sweep at 60, 70 and 80
/// digits found 0.27 best.
pub fn target_factor_digits(digits: u32, ratio: f64) -> f64 {
    f64::from(digits) * ratio
}

/// The standard ECM levels from the GMP-ECM documentation: factor digits, B1,
/// and the curves that give a good chance of finding a factor that size.
const LEVELS: [(f64, f64, f64); 6] = [
    (15.0, 2_000.0, 25.0),
    (20.0, 11_000.0, 90.0),
    (25.0, 50_000.0, 300.0),
    (30.0, 250_000.0, 700.0),
    (35.0, 1_000_000.0, 1_800.0),
    (40.0, 3_000_000.0, 5_100.0),
];

/// B1 and curve count for searching to `factor_digits`, interpolated
/// geometrically between the standard levels and clamped to the table's ends.
pub fn budget_for(factor_digits: f64) -> (u64, u32) {
    let (first, last) = (LEVELS[0], LEVELS[LEVELS.len() - 1]);
    let (b1, curves) = if factor_digits.is_nan() || factor_digits <= first.0 {
        (first.1, first.2)
    } else if factor_digits >= last.0 {
        (last.1, last.2)
    } else {
        let i = LEVELS.iter().rposition(|level| level.0 <= factor_digits).expect("inside the table");
        let (lo, hi) = (LEVELS[i], LEVELS[i + 1]);
        let t = (factor_digits - lo.0) / (hi.0 - lo.0);
        let between = |a: f64, b: f64| (a.ln() + t * (b.ln() - a.ln())).exp();
        (between(lo.1, hi.1), between(lo.2, hi.2))
    };
    (b1.round() as u64, curves.round() as u32)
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
/// that tried ECM first, on a machine `slowdown` times slower than the reference.
pub fn best_target(digits: u32, classes: &[FactorClass], slowdown: f64) -> Option<(u32, f64)> {
    let total: u64 = classes.iter().map(|c| c.count).sum();
    if total == 0 {
        return None;
    }
    let sieve = sieve_secs(digits) * slowdown;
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
        assert_eq!(best_target(70, &[class(35, 10, 20.0)], 1.0).unwrap().0, 0);
        assert_eq!(best_target(70, &[], 1.0), None);
    }

    #[test]
    fn slower_machines_get_proportionally_more_ecm_time() {
        assert_eq!(ecm_time(70, 0.3, 2.0), ecm_time(70, 0.6, 1.0));
        // A class ECM finishes in 15 s loses to a 17.5 s sieve here, but wins
        // against a sieve three times slower.
        let classes = [class(23, 10, 15.0), class(0, 10, 60.0)];
        assert_eq!(best_target(70, &classes, 1.0).unwrap().0, 0);
        assert_eq!(best_target(70, &classes, 3.0).unwrap().0, 23);
    }

    #[test]
    fn calibration_rejects_implausible_slowdowns() {
        assert_eq!(slowdown_from(CALIBRATION_REFERENCE_SECS), Some(1.0));
        assert_eq!(slowdown_from(CALIBRATION_REFERENCE_SECS * 2.5), Some(2.5));
        assert_eq!(slowdown_from(0.0), None);
        assert_eq!(slowdown_from(f64::NAN), None);
        assert_eq!(slowdown_from(1_000.0), None);
    }

    #[test]
    fn measures_this_machine() {
        let slowdown = measure_slowdown().expect("the calibration number factors");
        assert!((SLOWDOWN_RANGE.0..=SLOWDOWN_RANGE.1).contains(&slowdown));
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
        let (target, secs) = best_target(70, &classes, 1.0).unwrap();
        assert_eq!(target, 23);
        assert!(secs < sieve_secs(70) / 2.0, "{secs}");
    }

    #[test]
    fn budgets_follow_the_standard_levels() {
        assert_eq!(budget_for(20.0), (11_000, 90));
        assert_eq!(budget_for(10.0), (2_000, 25));
        assert_eq!(budget_for(f64::NAN), (2_000, 25));
        assert_eq!(budget_for(99.0), (3_000_000, 5_100));
        let (b1, curves) = budget_for(22.5);
        assert!((11_000..50_000).contains(&b1) && (90..300).contains(&curves), "{b1} {curves}");
    }

    #[test]
    fn rusqsieve_budgets_land_near_the_sweep_winners() {
        // Best in the sweep: 2,000 x 50 at 60 digits, 11,000 x 90 at 70 and
        // 25,000 x 150 at 80. Each should be within a factor of 2 in B1.
        for (digits, best_b1) in [(60, 2_000.0), (70, 11_000.0), (80, 25_000.0)] {
            let (b1, _) = budget_for(target_factor_digits(digits, 0.27));
            let ratio = b1 as f64 / best_b1;
            assert!((0.5..=2.0).contains(&ratio), "{digits} digits: B1 {b1}");
        }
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
        assert_eq!(ecm_time(5_000, 0.3, 1.0), cap);
        assert_eq!(ecm_time(u32::MAX, 0.3, 1.0), cap);
        assert_eq!(ecm_time(70, f64::INFINITY, 1.0), cap);
        assert_eq!(ecm_time(70, 0.3, f64::INFINITY), cap);
        assert_eq!(ecm_time(70, f64::NAN, 1.0), Duration::ZERO);
        assert_eq!(ecm_time(70, -1.0, 1.0), Duration::ZERO);
    }

    #[test]
    fn ecm_time_rises_with_size() {
        let at = |d| ecm_time(d, 0.3, 1.0).as_secs_f64();
        assert!(at(60) < 1.0 && at(70) > 4.0 && at(80) > 40.0, "{} {} {}", at(60), at(70), at(80));
    }
}
