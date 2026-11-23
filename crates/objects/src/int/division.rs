//! Division of normalized little-endian 64-bit-limb magnitudes: Knuth's algorithm D with a
//! Möller–Granlund reciprocal, a short quotient estimated from leading limbs and corrected
//! against one product, and recursive Burnikel–Ziegler division over [`product`]
//! multiplication.

use core::cmp::Ordering;

use super::product::{self, add_assign, compare, sub_assign, trim};

/// Divisor and quotient limbs from which Burnikel–Ziegler replaces schoolbook division; also
/// the largest block its recursion hands to the schoolbook base case.
pub(super) const BURNIKEL_ZIEGLER: usize = 64;

/// The Möller–Granlund reciprocal `⌊(β² - 1)/d⌋ - β` of a word with its top bit set.
pub(super) fn reciprocal(d: u64) -> u64 {
    debug_assert!(d >> 63 == 1);
    (u128::MAX / u128::from(d)) as u64
}

/// `(⌊u/d⌋, u mod d)` for `u = u1·β + u0` with `u1 < d`, `d`'s top bit set and `v` its
/// [`reciprocal`] (Möller and Granlund, "Improved division by invariant integers", alg. 4).
#[inline(always)]
pub(super) fn div_2by1(u1: u64, u0: u64, d: u64, v: u64) -> (u64, u64) {
    // u1·(v + β) + u0 < β², so the sum cannot overflow.
    let q = u128::from(v) * u128::from(u1) + (u128::from(u1) << 64 | u128::from(u0));
    let mut q1 = ((q >> 64) as u64).wrapping_add(1);
    let mut r = u0.wrapping_sub(q1.wrapping_mul(d));
    if r > q as u64 {
        q1 = q1.wrapping_sub(1);
        r = r.wrapping_add(d);
    }
    if r >= d {
        q1 += 1;
        r -= d;
    }
    (q1, r)
}

/// `(⌊a/b⌋, a mod b)` for normalized `a` and nonzero normalized `b`, both normalized.
pub(super) fn divide(a: &[u64], b: &[u64]) -> (Vec<u64>, Vec<u64>) {
    debug_assert!(b.last().is_some_and(|&top| top != 0) && a.last() != Some(&0));
    if compare(a, b).is_lt() {
        return (Vec::new(), a.to_vec());
    }
    let n = b.len();
    if n == 1 {
        return divide_word(a, b[0]);
    }
    let quotient_len = a.len() - n + 1;
    if n >= BURNIKEL_ZIEGLER && quotient_len >= BURNIKEL_ZIEGLER {
        return if 2 * (quotient_len + 2) < n {
            truncated(a, b)
        } else {
            burnikel_ziegler(a, b)
        };
    }
    let shift = b[n - 1].leading_zeros();
    let mut v = vec![0; n];
    shl_into(b, shift, &mut v);
    let mut u = vec![0; a.len() + 1];
    let carry = shl_into(a, shift, &mut u[..a.len()]);
    u[a.len()] = carry;
    let mut q = vec![0; quotient_len];
    schoolbook(&mut u, &v, &mut q);
    let mut r = vec![0; n];
    shr_into(&u[..n], shift, &mut r);
    trim(&mut q);
    trim(&mut r);
    (q, r)
}

/// Division by one limb through its normalized reciprocal.
fn divide_word(a: &[u64], d: u64) -> (Vec<u64>, Vec<u64>) {
    let shift = d.leading_zeros();
    let d = d << shift;
    let v = reciprocal(d);
    let mut q = vec![0; a.len() + 1];
    let mut rest = 0;
    let mut high = 0;
    for (i, &word) in a.iter().enumerate().rev() {
        let shifted = (high << shift) | word.unbounded_shr(64 - shift);
        (q[i + 1], rest) = div_2by1(rest, shifted, d, v);
        high = word;
    }
    (q[0], rest) = div_2by1(rest, high << shift, d, v);
    trim(&mut q);
    let r = rest >> shift;
    (q, if r == 0 { Vec::new() } else { vec![r] })
}

/// Knuth's algorithm D: divides `u` (`n + q.len()` limbs) by `v` (`n ≥ 2` limbs, top bit set),
/// where the top `n` limbs of `u` are below `v`. The quotient goes to `q`; the remainder
/// replaces `u[..n]`, and the limbs above it are zeroed.
fn schoolbook(u: &mut [u64], v: &[u64], q: &mut [u64]) {
    let n = v.len();
    debug_assert!(n >= 2 && v[n - 1] >> 63 == 1 && u.len() == n + q.len());
    let (top, next) = (v[n - 1], v[n - 2]);
    let recip = reciprocal(top);
    for j in (0..q.len()).rev() {
        let window = &mut u[j..=j + n];
        let (high, low) = (window[n], window[n - 1]);
        // The two-limb estimate is at most two too high; the third limb leaves at most one.
        let (mut digit, mut rest) = if high >= top {
            (u64::MAX, u128::from(low) + u128::from(top))
        } else {
            let (digit, rest) = div_2by1(high, low, top, recip);
            (digit, u128::from(rest))
        };
        let third = u128::from(window[n - 2]);
        while rest <= u128::from(u64::MAX) && u128::from(digit) * u128::from(next) > (rest << 64 | third) {
            digit -= 1;
            rest += u128::from(top);
        }
        let mut carry = 0_u128;
        for (word, &divisor) in window[..n].iter_mut().zip(v) {
            let product = u128::from(digit) * u128::from(divisor) + carry;
            let borrow;
            (*word, borrow) = word.overflowing_sub(product as u64);
            carry = (product >> 64) + u128::from(borrow);
        }
        if u128::from(window[n]) < carry {
            // One too high: add the divisor back.
            let mut carry = false;
            for (word, &divisor) in window[..n].iter_mut().zip(v) {
                (*word, carry) = word.carrying_add(divisor, carry);
            }
            digit -= 1;
        }
        window[n] = 0;
        q[j] = digit;
    }
}

/// A quotient much shorter than the divisor: divide the leading `2·len + 1` limbs of `a` by
/// the leading `len + 2` of `b` (`len` the quotient's limb bound). Dropping the same low limbs
/// from both moves `a/b` by less than `q/β^(len+1) < 1/β`, so the estimate is within one of
/// the quotient; one product of it with `b` corrects it.
fn truncated(a: &[u64], b: &[u64]) -> (Vec<u64>, Vec<u64>) {
    let n = b.len();
    let skip = n - (a.len() - n + 3);
    let (mut q, _) = divide(&a[skip..], &b[skip..]);
    let mut multiple = product::multiply(&q, b);
    trim(&mut multiple);
    while compare(&multiple, a).is_gt() {
        decrement(&mut q);
        sub_assign(&mut multiple, b);
        trim(&mut multiple);
    }
    let mut r = a.to_vec();
    sub_assign(&mut r, &multiple);
    trim(&mut r);
    while compare(&r, b).is_ge() {
        increment(&mut q);
        sub_assign(&mut r, b);
        trim(&mut r);
    }
    trim(&mut q);
    (q, r)
}

/// Burnikel and Ziegler's recursive division ("Fast recursive division", 1998) with V8's block
/// sizing: the divisor is padded to `n = j·2^k` limbs with `j` at most the threshold, so the
/// halving recursion of [`d2n1n`] ends in schoolbook blocks of `j` limbs, and the dividend is
/// split into `t` blocks of `n`.
fn burnikel_ziegler(a: &[u64], b: &[u64]) -> (Vec<u64>, Vec<u64>) {
    let s = b.len();
    let levels = usize::BITS - (s / BURNIKEL_ZIEGLER).leading_zeros();
    let j = s.div_ceil(1 << levels);
    let n = j << levels;
    let sigma = b[s - 1].leading_zeros();
    let pad = n - s;
    let mut divisor = vec![0; n];
    shl_into(b, sigma, &mut divisor[pad..]);
    // The shifted dividend must be below 2^(64·t·n - 1), so its top block is below the
    // normalized divisor.
    let bits = (a.len() as u64 - 1) * 64 + u64::from(a[a.len() - 1].bit_width()) + u64::from(sigma) + 64 * pad as u64;
    let t = usize::try_from((bits + 1).div_ceil(64 * n as u64)).expect("block count").max(2);
    let mut dividend = vec![0; t * n];
    let carry = shl_into(a, sigma, &mut dividend[pad..pad + a.len()]);
    if carry != 0 {
        dividend[pad + a.len()] = carry;
    }
    let mut quotient = vec![0; (t - 1) * n];
    let mut scratch = vec![0; n + product::scratch_len(n / 2)];
    for i in (0..t - 1).rev() {
        d2n1n(&mut dividend[i * n..(i + 2) * n], &divisor, &mut quotient[i * n..(i + 1) * n], &mut scratch);
    }
    let mut remainder = vec![0; s];
    shr_into(&dividend[pad..n], sigma, &mut remainder);
    trim(&mut quotient);
    trim(&mut remainder);
    (quotient, remainder)
}

/// D2n1n: `q = ⌊a/b⌋` (`n` limbs) for `a` (`2n` limbs) below `b·β^n`, with `b`'s top bit set.
/// The remainder replaces `a[..n]`, and `a[n..]` is zeroed.
fn d2n1n(a: &mut [u64], b: &[u64], q: &mut [u64], scratch: &mut [u64]) {
    let n = b.len();
    if n % 2 == 1 || n < BURNIKEL_ZIEGLER {
        schoolbook(a, b, q);
        return;
    }
    let h = n / 2;
    let (low, high) = q.split_at_mut(h);
    d3n2n(&mut a[h..], b, high, scratch);
    d3n2n(&mut a[..3 * h], b, low, scratch);
}

/// D3n2n: `q = ⌊a/b⌋` (`h` limbs) for `a` (`3h` limbs) below `b·β^h`, `b` (`2h` limbs) with
/// its top bit set. The remainder replaces `a[..2h]`, and `a[2h..]` is zeroed.
fn d3n2n(a: &mut [u64], b: &[u64], q: &mut [u64], scratch: &mut [u64]) {
    let h = q.len();
    let (b2, b1) = b.split_at(h);
    // `a < b·β^h` bounds the top block by `b1`. Below it, divide the top two blocks by `b1`;
    // at equality the quotient block is β^h - 1 and the remainder `a2 + b1`.
    if a[2 * h..].iter().rev().cmp(b1.iter().rev()) == Ordering::Less {
        d2n1n(&mut a[h..], b1, q, scratch);
    } else {
        q.fill(u64::MAX);
        let borrow = sub_assign(&mut a[2 * h..], b1);
        let carry = add_assign(&mut a[h..], b1);
        debug_assert!(!borrow && !carry);
    }
    // Subtract `q·b2` from the remainder and the low block, adding `b` back while negative
    // (at most twice).
    let (partial, rest) = scratch.split_at_mut(2 * h);
    product::mul_into(q, b2, partial, rest);
    let mut negative = sub_assign(a, partial);
    while negative {
        negative = !add_assign(a, b);
        decrement(q);
    }
}

/// `x << shift` (`shift < 64`) into the first `x.len()` limbs of `out`; the bits shifted out.
fn shl_into(x: &[u64], shift: u32, out: &mut [u64]) -> u64 {
    let mut carry = 0;
    for (dest, &word) in out.iter_mut().zip(x) {
        *dest = (word << shift) | carry;
        carry = word.unbounded_shr(64 - shift);
    }
    carry
}

/// `x >> shift` (`shift < 64`) into `out`, which has as many limbs as `x`.
fn shr_into(x: &[u64], shift: u32, out: &mut [u64]) {
    for (i, dest) in out.iter_mut().enumerate() {
        let above = x.get(i + 1).copied().unwrap_or(0);
        *dest = (x[i] >> shift) | above.unbounded_shl(64 - shift);
    }
}

/// Subtracts one from a nonzero magnitude.
fn decrement(x: &mut [u64]) {
    for word in x {
        let borrow;
        (*word, borrow) = word.overflowing_sub(1);
        if !borrow {
            return;
        }
    }
}

/// Adds one, growing the magnitude when it carries out.
fn increment(x: &mut Vec<u64>) {
    for word in x.iter_mut() {
        let carry;
        (*word, carry) = word.overflowing_add(1);
        if !carry {
            return;
        }
    }
    x.push(1);
}

#[cfg(test)]
mod tests {
    use super::super::product::tests::{Words, big};
    use super::*;
    use num_bigint::BigUint;

    fn check(a: &[u64], b: &[u64], context: &str) {
        let (q, r) = divide(a, b);
        let (want_q, want_r) = num_integer::Integer::div_rem(&big(a), &big(b));
        assert_eq!((big(&q), big(&r)), (want_q, want_r), "{context}: {} / {} limbs", a.len(), b.len());
        assert!(q.last() != Some(&0) && r.last() != Some(&0), "{context}: untrimmed result");
    }

    #[test]
    fn reciprocal_division_matches_wide_division() {
        let mut words = Words(0x0123_4567_89ab_cdef);
        for _ in 0..10_000 {
            let d = words.next() | 1 << 63;
            let u1 = words.next() % d;
            let u0 = words.next();
            let u = u128::from(u1) << 64 | u128::from(u0);
            let want = ((u / u128::from(d)) as u64, (u % u128::from(d)) as u64);
            assert_eq!(div_2by1(u1, u0, d, reciprocal(d)), want);
        }
        for d in [1 << 63, u64::MAX, (1 << 63) + 1] {
            for (u1, u0) in [(0, 0), (d - 1, u64::MAX), (d - 1, 0), (0, u64::MAX)] {
                let u = u128::from(u1) << 64 | u128::from(u0);
                let want = ((u / u128::from(d)) as u64, (u % u128::from(d)) as u64);
                assert_eq!(div_2by1(u1, u0, d, reciprocal(d)), want);
            }
        }
    }

    #[test]
    fn quotients_match_the_backend_across_every_path() {
        let mut words = Words(0x5851_f42d_4c95_7f2d);
        // Divisor lengths around the schoolbook and Burnikel–Ziegler thresholds and the
        // block sizing; quotient lengths from one limb through truncation, the threshold,
        // balanced and many-block dividends.
        let divisors = [1, 2, 3, 31, 63, 64, 65, 100, 127, 128, 129, 200, 257, 500, 1100, 2500];
        let quotients = [1, 2, 10, 50, 63, 64, 65, 100, 300, 1000, 3000];
        for &n in &divisors {
            for &len in &quotients {
                for pattern in 0..5 {
                    let b = words.limbs(n, pattern);
                    let a = words.limbs(n + len - 1, (pattern + len) % 5);
                    check(&a, &b, "random");
                    // Near multiples: q·b - 1, q·b and q·b + b - 1, whose quotients sit at
                    // the boundary of every estimate.
                    let q = words.limbs(len, (pattern + 3) % 5);
                    let qb = big(&q) * big(&b);
                    for value in [&qb - 1_u32, qb.clone(), &qb + big(&b) - 1_u32] {
                        let a = value.to_u64_digits();
                        check(&a, &b, "near multiple");
                    }
                }
            }
        }
    }

    #[test]
    fn burnikel_ziegler_handles_saturated_quotient_blocks() {
        // A dividend whose top block equals the divisor's top half takes D3n2n's β^h - 1
        // quotient block: b·β^k - 1, b·(β^k - 1) and b·β^k + b - 1 for all-ones and
        // lone-high-bit divisors.
        let mut words = Words(0x2b99_2ddf_a232_49d6);
        for n in [64, 65, 128, 200, 256, 1000] {
            for pattern in [0, 1, 2, 4] {
                let b = words.limbs(n, pattern);
                for k in [n / 2, n, n + 1, 2 * n] {
                    let shifted = big(&b) << (64 * k);
                    for value in [&shifted - 1_u32, &shifted - big(&b), &shifted + big(&b) - 1_u32] {
                        check(&value.to_u64_digits(), &b, "saturated");
                    }
                }
            }
        }
        // Equal and smaller dividends.
        let b = words.limbs(300, 0);
        check(&b, &b, "equal");
        let (q, r) = divide(&b[..299], &b);
        assert!(q.is_empty() && big(&r) == big(&b[..299]));
        assert_eq!(divide(&[5], &[7]), (Vec::new(), vec![5]));
        assert_eq!(BigUint::from(3_u32), big(&divide(&[21], &[7]).0));
    }
}
