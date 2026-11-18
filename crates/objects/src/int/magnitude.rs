//! Magnitude operations for cases where general long division does unnecessary work.

use num_bigint::BigUint;

/// Modulo `2^(64k) - c` for a word-sized `c`. Substitute `c` for each power of the
/// radix: each block costs one scalar multiply-add, with no temporary digit allocations.
/// Limit the stack workspace and use ordinary division outside the small-product case.
pub(crate) fn near_radix_mod(a: &BigUint, m: &BigUint) -> Option<BigUint> {
    const WORDS: usize = 16;
    let mut modulus = m.iter_u64_digits();
    let k = modulus.len();
    if !(2..=WORDS).contains(&k) {
        return None;
    }
    let low = modulus.next()?;
    let c = low.wrapping_neg();
    if c == 0 || !modulus.all(|word| word == u64::MAX) {
        return None;
    }
    let len = a.iter_u64_digits().len();
    if len <= k || len > 3 * k {
        return None;
    }
    let mut buffer = [0_u64; WORDS];
    let words = &mut buffer[..k];
    let mut start = (len - 1) / k * k;
    for (word, digit) in words.iter_mut().zip(a.iter_u64_digits().skip(start)) {
        *word = digit;
    }
    while start != 0 {
        start -= k;
        let mut carry = 0_u64;
        for (word, digit) in words.iter_mut().zip(a.iter_u64_digits().skip(start)) {
            let sum = u128::from(*word) * u128::from(c) + u128::from(digit) + u128::from(carry);
            *word = sum as u64;
            carry = (sum >> 64) as u64;
        }
        // Fold the carry at the same radix. k >= 2, so after the first addition any
        // further overflow is at most one and cannot overflow again after wraparound.
        while carry != 0 {
            let mut add = u128::from(carry) * u128::from(c);
            for word in &mut *words {
                add += u128::from(*word);
                *word = add as u64;
                add >>= 64;
                if add == 0 {
                    break;
                }
            }
            carry = add as u64;
        }
    }
    // The accumulator is below the radix. If >= m, subtracting m is just adding c
    // to the low word and discarding the carry through all higher all-ones words.
    if words[0] >= low && words[1..].iter().all(|&word| word == u64::MAX) {
        return Some(BigUint::from(words[0] - low));
    }
    let mut digits = [0_u32; 2 * WORDS];
    for (pair, &word) in digits.chunks_exact_mut(2).zip(words.iter()) {
        pair[0] = word as u32;
        pair[1] = (word >> 32) as u32;
    }
    Some(BigUint::from_slice(&digits[..2 * k]))
}

/// Divisor bits above which num-bigint divides with Burnikel–Ziegler (more than 64 64-bit
/// digits; it also needs a dividend over 128 digits).
const SHORT_QUOTIENT_MIN_DIVISOR_BITS: u64 = 64 * 64;

/// Divisor bits kept beyond the quotient's length when estimating it from the top bits;
/// bounds the estimate's error to one.
const SHORT_QUOTIENT_GUARD_BITS: u64 = 128;

/// Truncating `(a / b, a % b)` when the quotient is short next to a large divisor, else
/// `None`.
///
/// num-bigint's Burnikel–Ziegler division pads the dividend to a power-of-two digit count
/// and recurses as if the quotient were as long as the dividend, so a one-digit quotient of
/// two 8k-bit operands costs several half-size multiplications, where CPython's schoolbook
/// `x_divrem` costs O(n·(m-n+1)). Here the quotient comes from the top bits: dropping `s` low
/// bits from both operands while the divisor keeps `k = qbits + 128` bits, the error of
/// `⌊(a>>s)/(b>>s)⌋` is below `2^(2-128) + 2^(1-k)`, so it is within one of `⌊a/b⌋`. The
/// exact remainder then costs one short-by-long multiplication and a subtraction.
pub(crate) fn short_quotient_divrem(a: &BigUint, b: &BigUint) -> Option<(BigUint, BigUint)> {
    let b_bits = b.bits();
    let a_bits = a.bits();
    if b_bits <= SHORT_QUOTIENT_MIN_DIVISOR_BITS || a_bits < b_bits {
        return None;
    }
    let keep = a_bits - b_bits + 1 + SHORT_QUOTIENT_GUARD_BITS;
    // Only while the truncated problem is much smaller than the original one.
    if keep.saturating_mul(5) > b_bits {
        return None;
    }
    let shift = (b_bits - keep) as usize;
    let mut q = (a >> shift) / (b >> shift);
    let mut product = &q * b;
    while product > *a {
        q -= 1_u32;
        product -= b;
    }
    let mut r = a - product;
    while r >= *b {
        q += 1_u32;
        r -= b;
    }
    Some((q, r))
}
