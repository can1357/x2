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
