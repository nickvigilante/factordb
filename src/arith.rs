use num_bigint::BigUint;
use num_integer::Integer;
use num_traits::{One, Zero};

const BASES: [u32; 12] = [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37];

/// Strong probable-prime test to the first twelve prime bases.
///
/// Deterministic below 3.3 * 10^24; above that a composite passing all twelve
/// bases is possible in principle but has never been observed in practice.
pub fn is_probable_prime(n: &BigUint) -> bool {
    let two = BigUint::from(2u32);
    if *n < two {
        return false;
    }
    for &p in &BASES {
        let p = BigUint::from(p);
        if *n == p {
            return true;
        }
        if (n % &p).is_zero() {
            return false;
        }
    }

    let n_minus_1 = n - 1u32;
    let s = n_minus_1.trailing_zeros().unwrap_or(0);
    let d = &n_minus_1 >> s;

    'bases: for &a in &BASES {
        let mut x = BigUint::from(a).modpow(&d, n);
        if x.is_one() || x == n_minus_1 {
            continue;
        }
        for _ in 1..s {
            x = x.modpow(&two, n);
            if x == n_minus_1 {
                continue 'bases;
            }
        }
        return false;
    }
    true
}

pub fn is_proper_divisor(f: &BigUint, n: &BigUint) -> bool {
    !f.is_one() && f < n && !f.is_zero() && n.is_multiple_of(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn big(s: &str) -> BigUint {
        s.parse().unwrap()
    }

    #[test]
    fn small_numbers() {
        let primes: Vec<u32> = (0..200u32)
            .filter(|&n| n >= 2 && (2..n).all(|d| n % d != 0))
            .collect();
        for n in 0..200u32 {
            assert_eq!(
                is_probable_prime(&BigUint::from(n)),
                primes.contains(&n),
                "n = {n}"
            );
        }
    }

    #[test]
    fn mersenne_primes_and_composites() {
        assert!(is_probable_prime(&big("618970019642690137449562111")));
        assert!(is_probable_prime(&big(
            "170141183460469231731687303715884105727"
        )));
        // 2^67 - 1 = 193707721 * 761838257287
        assert!(!is_probable_prime(&big("147573952589676412927")));
    }

    #[test]
    fn strong_pseudoprime_to_base_2_is_rejected() {
        assert!(!is_probable_prime(&BigUint::from(3_215_031_751u64)));
    }

    #[test]
    fn proper_divisors() {
        let n = BigUint::from(91u32);
        assert!(is_proper_divisor(&BigUint::from(7u32), &n));
        assert!(!is_proper_divisor(&BigUint::from(1u32), &n));
        assert!(!is_proper_divisor(&n, &n));
        assert!(!is_proper_divisor(&BigUint::from(0u32), &n));
        assert!(!is_proper_divisor(&BigUint::from(5u32), &n));
    }
}
