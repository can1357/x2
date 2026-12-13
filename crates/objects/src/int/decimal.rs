//! Decimal conversion of large magnitudes by divide and conquer over the powers
//! `10^(19·2^i)`. Each level costs balanced divisions (to text) or multiplications (from text)
//! by [`division`] and [`product`], instead of the quadratic digit-group loops.

use std::cell::Cell;

use super::DIGIT_PAIRS;
use super::division::{self, div_2by1, reciprocal};
use super::product::{self, add_assign, compare, trim};

/// `10^19`, the largest power of ten in a limb; its top bit is set.
const GROUP: u64 = 10_000_000_000_000_000_000;
/// Decimal digits in a [`GROUP`].
const GROUP_DIGITS: usize = 19;
/// Blocks of at most this many limbs convert by the quadratic group loops.
const BASE_LIMBS: usize = 32;
/// Digits from which text converts by divide and conquer; shorter text takes num-bigint's
/// quadratic parser.
pub(super) const PARSE_MIN_DIGITS: usize = 2 * BASE_LIMBS * GROUP_DIGITS;
/// Highest power level (`10^(19·2^i)`) retained per thread (~128 KiB total).
const MAX_CACHED_LEVEL: usize = 14;

std::thread_local! {
    static POWERS_CACHE: Cell<Vec<Vec<u64>>> = const { Cell::new(Vec::new()) };
}

/// Calls `f` with `powers[i] = 10^(19·2^i)` for `i < count`, caching up to [`MAX_CACHED_LEVEL`].
fn with_powers<T>(count: usize, f: impl FnOnce(&[Vec<u64>]) -> T) -> T {
    let mut powers = POWERS_CACHE.with(Cell::take);
    if powers.len() < count {
        powers.reserve(count - powers.len());
        while powers.len() < count {
            let next = match powers.last() {
                None => vec![GROUP],
                Some(previous) => {
                    let mut next = product::square(previous);
                    trim(&mut next);
                    next
                }
            };
            powers.push(next);
        }
    }
    let result = f(&powers[..count]);
    if powers.len() > MAX_CACHED_LEVEL {
        powers.truncate(MAX_CACHED_LEVEL);
    }
    POWERS_CACHE.with(|slot| slot.set(powers));
    result
}

/// The smallest level whose blocks of `19·2^level` digits hold `digits` digits.
const fn level_for(digits: usize) -> usize {
    let mut level = 0;
    while GROUP_DIGITS << level < digits {
        level += 1;
    }
    level
}

/// The decimal digits of a normalized nonzero magnitude, without leading zeros.
pub(super) fn to_decimal(x: &[u64]) -> Vec<u8> {
    let top = x[x.len() - 1];
    let bits = (x.len() as u64 - 1) * 64 + u64::from(top.bit_width());
    // An upper bound on the digit count: 1234/4096 exceeds log10(2).
    let digits = usize::try_from(bits * 1234 / 4096 + 1).expect("digit count");
    let level = level_for(digits);
    let mut out = vec![b'0'; GROUP_DIGITS << level];
    with_powers(level, |powers| convert(x, level, powers, &mut out));
    let start = out.iter().position(|&digit| digit != b'0').unwrap_or(out.len() - 1);
    out.drain(..start);
    out
}

/// Writes `x < 10^(19·2^level)` as exactly `out.len() = 19·2^level` digits into `out`,
/// which holds zeros: the quotient and remainder by `10^(19·2^(level-1))` fill its halves.
fn convert(x: &[u64], level: usize, powers: &[Vec<u64>], out: &mut [u8]) {
    let x = product::trimmed(x);
    if x.len() <= BASE_LIMBS || level == 0 {
        basecase(x, out);
        return;
    }
    let (high, low) = out.split_at_mut(out.len() / 2);
    let power = &powers[level - 1];
    if compare(x, power).is_lt() {
        convert(x, level - 1, powers, low);
        return;
    }
    let (q, r) = division::divide(x, power);
    convert(&q, level - 1, powers, high);
    convert(&r, level - 1, powers, low);
}

/// Peels digit groups off a short magnitude by division with a reciprocal, right-aligning
/// the digits in `out` (whose length is a multiple of 19).
fn basecase(x: &[u64], out: &mut [u8]) {
    let mut stack = [0_u64; BASE_LIMBS];
    let mut heap;
    let work: &mut [u64] = if x.len() <= BASE_LIMBS {
        stack[..x.len()].copy_from_slice(x);
        &mut stack[..x.len()]
    } else {
        heap = x.to_vec();
        &mut heap
    };
    let mut len = work.len();
    let v = reciprocal(GROUP);
    let mut end = out.len();
    while len > 0 {
        let mut group = 0;
        for word in work[..len].iter_mut().rev() {
            (*word, group) = div_2by1(group, *word, GROUP, v);
        }
        while len > 0 && work[len - 1] == 0 {
            len -= 1;
        }
        let slice = &mut out[end - GROUP_DIGITS..end];
        let mut pos = GROUP_DIGITS;
        while pos >= 2 {
            pos -= 2;
            let pair = (group % 100) as usize * 2;
            group /= 100;
            slice[pos] = DIGIT_PAIRS[pair];
            slice[pos + 1] = DIGIT_PAIRS[pair + 1];
        }
        debug_assert!(group < 10);
        slice[0] = b'0' + group as u8;
        end -= GROUP_DIGITS;
    }
}

/// The normalized magnitude of nonempty ASCII decimal digits.
pub(super) fn parse_decimal(digits: &[u8]) -> Vec<u64> {
    let level = level_for(digits.len());
    with_powers(level, |powers| parse(digits, level, powers))
}

/// The magnitude of at most `19·2^level` digits: the high digits times
/// `10^(19·2^(level-1))` plus the low `19·2^(level-1)`.
fn parse(digits: &[u8], level: usize, powers: &[Vec<u64>]) -> Vec<u64> {
    if level == 0 || digits.len() <= BASE_LIMBS * GROUP_DIGITS {
        return parse_basecase(digits);
    }
    let half = GROUP_DIGITS << (level - 1);
    if digits.len() <= half {
        return parse(digits, level - 1, powers);
    }
    let (high, low) = digits.split_at(digits.len() - half);
    let high = parse(high, level - 1, powers);
    let low = parse(low, level - 1, powers);
    let mut x = product::multiply(&high, &powers[level - 1]);
    let carry = add_assign(&mut x, &low);
    debug_assert!(!carry);
    trim(&mut x);
    x
}

/// Multiplies in one digit group at a time, the first one shortened to align the rest.
fn parse_basecase(digits: &[u8]) -> Vec<u64> {
    let mut x: Vec<u64> = Vec::with_capacity(digits.len() / GROUP_DIGITS + 1);
    let head = match digits.len() % GROUP_DIGITS {
        0 => GROUP_DIGITS.min(digits.len()),
        head => head,
    };
    let (first, rest) = digits.split_at(head);
    for group in core::iter::once(first).chain(rest.chunks(GROUP_DIGITS)) {
        let value = group.iter().fold(0, |value, &digit| value * 10 + u64::from(digit - b'0'));
        let scale = 10_u64.pow(group.len() as u32);
        let mut carry = u128::from(value);
        for word in &mut x {
            let product = u128::from(*word) * u128::from(scale) + carry;
            *word = product as u64;
            carry = product >> 64;
        }
        if carry != 0 {
            x.push(carry as u64);
        }
    }
    x
}

#[cfg(test)]
mod tests {
    use super::super::product::tests::{Words, big};
    use super::*;
    use num_bigint::BigUint;

    #[test]
    fn decimal_text_round_trips_against_the_backend() {
        let mut words = Words(0xd1b5_4a32_d192_ed03);
        let mut cases: Vec<BigUint> = Vec::new();
        for n in [1, 2, 3, 31, 32, 33, 64, 65, 200, 600, 1000, 2500] {
            for pattern in 0..5 {
                cases.push(big(&words.limbs(n, pattern)));
            }
        }
        // Powers of ten and their neighbours fill every block exactly or leave it empty.
        for exponent in [19_u32, 38, 607, 608, 609, 1216, 4864, 9728, 20000] {
            let power = BigUint::from(10_u32).pow(exponent);
            cases.push(&power - 1_u32);
            cases.push(&power + 1_u32);
            cases.push(power);
        }
        for value in cases {
            let want = value.to_str_radix(10);
            let text = to_decimal(&value.to_u64_digits());
            assert_eq!(core::str::from_utf8(&text).expect("ASCII"), want, "{} limbs", value.to_u64_digits().len());
            assert_eq!(big(&parse_decimal(want.as_bytes())), value, "parse {} digits", want.len());
        }
        // Leading zeros parse away.
        let padded = format!("{}{}", "0".repeat(3000), "12345678901234567890");
        assert_eq!(big(&parse_decimal(padded.as_bytes())), BigUint::from(12_345_678_901_234_567_890_u128));
        assert!(parse_decimal("0".repeat(5000).as_bytes()).is_empty());
    }
}
