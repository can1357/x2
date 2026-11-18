//! Word arithmetic on inline magnitudes and fast cases of large-integer division.

use core::cmp::Ordering;

use num_bigint::BigUint;

use super::MEDIUM_LIMBS;

/// Compares normalized, little-endian magnitudes.
pub fn order(a: &[u64], b: &[u64]) -> Ordering {
    a.len()
        .cmp(&b.len())
        .then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

/// Adds two magnitudes into caller-provided scratch of more limbs than either.
pub fn add(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    let (low, high) = out.split_at_mut(b.len());
    let mut carry = false;
    for ((digit, &x), &y) in low.iter_mut().zip(a).zip(b) {
        (*digit, carry) = x.carrying_add(y, carry);
    }
    for (digit, &x) in high.iter_mut().zip(&a[b.len()..]) {
        (*digit, carry) = x.overflowing_add(u64::from(carry));
    }
    if carry {
        out[a.len()] = 1;
    }
    a.len() + usize::from(carry)
}

/// Subtracts normalized `b` from `a` (which must be at least as large, so no longer) into
/// the first `a.len()` limbs of `out`.
pub fn sub(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let (low, high) = out[..a.len()].split_at_mut(b.len());
    let mut borrow = false;
    for ((digit, &x), &y) in low.iter_mut().zip(a).zip(b) {
        (*digit, borrow) = x.borrowing_sub(y, borrow);
    }
    for (digit, &x) in high.iter_mut().zip(&a[b.len()..]) {
        (*digit, borrow) = x.overflowing_sub(u64::from(borrow));
    }
    debug_assert!(!borrow);
    a.len()
}

/// Replaces the magnitude `out[..len]` with `b - out[..len]` (`b` at least as large), in
/// all `b.len()` limbs of `out`; the limbs of `out` past `len` are read as zero.
pub fn sub_from(b: &[u64], out: &mut [u64], len: usize) -> usize {
    let mut borrow = false;
    for (index, (digit, &x)) in out.iter_mut().zip(b).enumerate() {
        let y = if index < len { *digit } else { 0 };
        (*digit, borrow) = x.borrowing_sub(y, borrow);
    }
    debug_assert!(!borrow);
    b.len()
}

/// Multiplies normalized magnitudes into zeroed caller-provided scratch.
pub fn mul(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    for (offset, &factor) in b.iter().enumerate() {
        let span = &mut out[offset..=offset + a.len()];
        let mut carry = 0;
        for (digit, &word) in span.iter_mut().zip(a) {
            let sum = u128::from(factor) * u128::from(word) + u128::from(*digit) + carry;
            *digit = sum as u64;
            carry = sum >> 64;
        }
        span[a.len()] = carry as u64;
    }
    a.len() + b.len()
}

/// Unsigned remainder of two inline magnitudes, writing only the divisor-width result.
pub fn remainder(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    if order(a, b).is_lt() {
        out[..a.len()].copy_from_slice(a);
        return a.len();
    }
    if let &[word] = b {
        let word = u128::from(word);
        out[0] = a
            .iter()
            .rev()
            .fold(0, |r, &digit| (r << 64 | u128::from(digit)) % word) as u64;
        return 1;
    }
    if let Some(len) = reduce_near_radix(|| a.iter().copied(), b.iter().copied(), out) {
        return len;
    }
    let n = b.len();
    let mut u = [0; MEDIUM_LIMBS + 1];
    let shift = long_division(a, b, &mut u, |_, _| {});
    for (digit, &[low, high]) in out.iter_mut().zip(u[..=n].array_windows()) {
        *digit = (low >> shift) | high.unbounded_shl(64 - shift);
    }
    n
}

/// Unsigned quotient of inline magnitudes, `a` no smaller than the nonzero `b`, into the low
/// `a.len() - b.len() + 1` limbs of zeroed `out`. Returns whether a remainder is left.
pub fn quotient(a: &[u64], b: &[u64], out: &mut [u64]) -> bool {
    if let &[word] = b {
        let word = u128::from(word);
        let mut rest = 0_u128;
        for (digit, &limb) in out[..a.len()].iter_mut().zip(a).rev() {
            let pair = rest << 64 | u128::from(limb);
            let q = pair / word;
            *digit = q as u64;
            rest = pair - q * word;
        }
        return rest != 0;
    }
    let mut u = [0; MEDIUM_LIMBS + 1];
    long_division(a, b, &mut u, |index, digit| out[index] = digit);
    u[..b.len()].iter().any(|&word| word != 0)
}

/// Knuth's algorithm D for a divisor of at least two limbs and a dividend of no fewer. Each
/// quotient limb goes to `store` with its index, most significant first; the remainder is
/// left in the low `b.len()` limbs of `u`, shifted left by the returned count, with a zero
/// limb above it.
fn long_division(
    a: &[u64],
    b: &[u64],
    u: &mut [u64; MEDIUM_LIMBS + 1],
    mut store: impl FnMut(usize, u64),
) -> u32 {
    // Normalize so the divisor's high bit is set; its leading two words then bound each
    // digit estimate to at most one too high.
    let n = b.len();
    let shift = b[n - 1].leading_zeros();
    let normalize = |source: &[u64], out: &mut [u64]| {
        let mut carry = 0;
        for (dest, &word) in out.iter_mut().zip(source) {
            *dest = (word << shift) | carry;
            carry = word.unbounded_shr(64 - shift);
        }
        carry
    };
    let mut divisor = [0; MEDIUM_LIMBS];
    let v = &mut divisor[..n];
    normalize(b, v);
    let carry = normalize(a, &mut u[..]);
    u[a.len()] = carry;
    let top = u128::from(v[n - 1]);
    let next = u128::from(v[n - 2]);
    for j in (0..=a.len() - n).rev() {
        let window = &mut u[j..=j + n];
        let high = u128::from(window[n]);
        let low = u128::from(window[n - 1]);
        let (mut q, mut r) = if high >= top {
            (u128::from(u64::MAX), low + top)
        } else {
            let pair = high << 64 | low;
            let q = pair / top;
            (q, pair - q * top)
        };
        while r <= u128::from(u64::MAX) && q * next > (r << 64 | u128::from(window[n - 2])) {
            q -= 1;
            r += top;
        }
        let mut carry = 0;
        for (digit, &word) in window.iter_mut().zip(v.iter()) {
            let product = q * u128::from(word) + carry;
            let borrow;
            (*digit, borrow) = digit.overflowing_sub(product as u64);
            carry = (product >> 64) + u128::from(borrow);
        }
        // The estimate was one too high when the subtraction borrowed past the window.
        let overshot = u128::from(window[n]) < carry;
        if overshot {
            let mut carry = false;
            for (digit, &word) in window.iter_mut().zip(v.iter()) {
                (*digit, carry) = digit.carrying_add(word, carry);
            }
        }
        store(j, (q - u128::from(overshot)) as u64);
    }
    u[n] = 0;
    shift
}

/// Modulo `2^(64k) - c` for a word-sized `c`. Substitute `c` for each power of the
/// radix: each block costs one scalar multiply-add, with no temporary digit allocations.
/// Limit the stack workspace and use ordinary division outside the small-product case.
pub fn near_radix_mod(a: &BigUint, m: &BigUint) -> Option<BigUint> {
    const WORDS: usize = 16;
    let mut words = [0_u64; WORDS];
    let k = reduce_near_radix(|| a.iter_u64_digits(), m.iter_u64_digits(), &mut words)?;
    let mut digits = [0_u32; 2 * WORDS];
    for (pair, &word) in digits.as_chunks_mut::<2>().0.iter_mut().zip(&words[..k]) {
        *pair = [word as u32, (word >> 32) as u32];
    }
    Some(BigUint::from_slice(&digits[..2 * k]))
}

fn reduce_near_radix<I: ExactSizeIterator<Item = u64>>(
    a: impl Fn() -> I,
    mut modulus: impl ExactSizeIterator<Item = u64>,
    out: &mut [u64],
) -> Option<usize> {
    let k = modulus.len();
    if !(2..=out.len()).contains(&k) {
        return None;
    }
    let low = modulus.next()?;
    let c = low.wrapping_neg();
    if c == 0 || !modulus.all(|word| word == u64::MAX) {
        return None;
    }
    let len = a().len();
    if len <= k || len > 3 * k {
        return None;
    }
    let words = &mut out[..k];
    let mut start = (len - 1) / k * k;
    for (word, digit) in words.iter_mut().zip(a().skip(start)) {
        *word = digit;
    }
    while start != 0 {
        start -= k;
        let mut carry = 0_u64;
        for (word, digit) in words.iter_mut().zip(a().skip(start)) {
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
        words[0] -= low;
        return Some(1);
    }
    Some(k)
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
pub fn short_quotient_divrem(a: &BigUint, b: &BigUint) -> Option<(BigUint, BigUint)> {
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
