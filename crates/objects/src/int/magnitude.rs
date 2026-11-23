//! Word arithmetic on inline magnitudes and fast paths for large-integer products and division.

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

/// Writes `a * word` without reading the destination.
#[inline]
pub fn mul_word(a: &[u64], word: u64, dest: &mut [u64]) -> usize {
    let carry = if word.is_power_of_two() {
        let shift = word.trailing_zeros();
        let mut carry = 0;
        for (dest, &limb) in dest.iter_mut().zip(a) {
            *dest = (limb << shift) | carry;
            carry = limb.unbounded_shr(64 - shift);
        }
        carry
    } else {
        let mut carry = 0_u128;
        for (dest, &limb) in dest.iter_mut().zip(a) {
            let product = u128::from(limb) * u128::from(word) + carry;
            *dest = product as u64;
            carry = product >> 64;
        }
        carry as u64
    };
    dest[a.len()] = carry;
    a.len() + usize::from(carry != 0)
}

/// Multiplies normalized magnitudes into zeroed caller-provided scratch.
pub fn mul(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    if let &[factor] = b {
        return mul_word(a, factor, out);
    }
    if let Some(len) = ntt_into(a, Some(b), out) {
        return len;
    }
    // Tile each row into a fixed number of limbs so LLVM can unroll the multiply-add
    // carry chain even when operand lengths are not compile-time constants.
    #[inline(always)]
    fn mac(digit: &mut u64, factor: u64, word: u64, carry: &mut u128) {
        let sum = u128::from(factor) * u128::from(word) + u128::from(*digit) + *carry;
        *digit = sum as u64;
        *carry = sum >> 64;
    }
    let (blocks, tail) = a.as_chunks::<4>();
    for (offset, &factor) in b.iter().enumerate() {
        let span = &mut out[offset..=offset + a.len()];
        let mut carry = 0;
        let (digits, top) = span.split_at_mut(a.len());
        let (dest, rest) = digits.as_chunks_mut::<4>();
        for (dest, block) in dest.iter_mut().zip(blocks) {
            for i in 0..4 {
                mac(&mut dest[i], factor, block[i], &mut carry);
            }
        }
        for (digit, &word) in rest.iter_mut().zip(tail) {
            mac(digit, factor, word, &mut carry);
        }
        top[0] = carry as u64;
    }
    a.len() + b.len()
}

/// Computes a square into zeroed storage.
pub fn square(a: &[u64], out: &mut [u64]) -> usize {
    ntt_into(a, None, out).unwrap_or_else(|| square_schoolbook(a, out))
}

/// Compute each off-diagonal product once, then combine twice their sum with the
/// diagonal squares in a single carry pass.
fn square_schoolbook(a: &[u64], out: &mut [u64]) -> usize {
    let n = a.len();
    for (i, &x) in a.iter().enumerate() {
        let mut carry = 0;
        for (digit, &y) in out[2 * i + 1..i + n].iter_mut().zip(&a[i + 1..]) {
            let z = u128::from(x) * u128::from(y) + u128::from(*digit) + carry;
            *digit = z as u64;
            carry = z >> 64;
        }
        out[i + n] = carry as u64;
    }
    let mut carry = 0;
    for (pair, &word) in out[..2 * n].as_chunks_mut::<2>().0.iter_mut().zip(a) {
        let diagonal = u128::from(word) * u128::from(word);
        let lo = 2 * u128::from(pair[0]) + u128::from(diagonal as u64) + carry;
        let hi = 2 * u128::from(pair[1]) + (diagonal >> 64) + (lo >> 64);
        *pair = [lo as u64, hi as u64];
        carry = hi >> 64;
    }
    debug_assert_eq!(carry, 0);
    2 * n
}

// Goldilocks prime: 7 is a primitive root and p - 1 is divisible by 2^32.
const NTT_MODULUS: u64 = 0xffff_ffff_0000_0001;
const NTT_EPSILON: u64 = u32::MAX as u64;
// Keep transform setup and padding out of the schoolbook/Karatsuba/Toom-Cook range.
const NTT_MIN_LIMBS: usize = 8192;

fn ntt_size(a: usize, b: usize) -> Option<usize> {
    if a.min(b) < NTT_MIN_LIMBS {
        return None;
    }
    // Four base-2^16 digits per limb, with enough padding for linear convolution.
    // Each coefficient is at most (n/2) * (2^16 - 1)^2 < 2^63 < p, so
    // one residue recovers the exact coefficient even at the maximum transform size.
    let n = a.checked_add(b)?.checked_mul(4)?.checked_next_power_of_two()?;
    (n as u64 <= 1 << 32 && n <= isize::MAX as usize / size_of::<u64>()).then_some(n)
}

#[inline]
fn ntt_add(a: u64, b: u64) -> u64 {
    let (mut sum, overflow) = a.overflowing_add(b);
    if overflow {
        sum += NTT_EPSILON;
    }
    if sum >= NTT_MODULUS {
        sum -= NTT_MODULUS;
    }
    sum
}

#[inline]
fn ntt_sub(a: u64, b: u64) -> u64 {
    let (diff, borrow) = a.overflowing_sub(b);
    if borrow { diff - NTT_EPSILON } else { diff }
}

#[inline]
fn ntt_mul(a: u64, b: u64) -> u64 {
    // Since 2^64 ≡ 2^32 - 1 and 2^96 ≡ -1 (mod p), split the 128-bit
    // product as low64 + mid32 * 2^64 + high32 * 2^96. No division is needed.
    let product = u128::from(a) * u128::from(b);
    let high = (product >> 64) as u64;
    let low = ntt_sub(product as u64, high >> 32);
    ntt_add(low, u64::from(high as u32) * NTT_EPSILON)
}

fn ntt_pow(mut base: u64, mut exponent: u64) -> u64 {
    let mut result = 1;
    while exponent != 0 {
        if exponent & 1 != 0 {
            result = ntt_mul(result, base);
        }
        base = ntt_mul(base, base);
        exponent >>= 1;
    }
    result
}

fn ntt_roots(n: usize) -> Vec<u64> {
    let mut roots = vec![0; n];
    let root = ntt_pow(7, (NTT_MODULUS - 1) / n as u64);
    roots[n / 2] = 1;
    let mut power = 1;
    for weight in &mut roots[n / 2 + 1..] {
        power = ntt_mul(power, root);
        *weight = power;
    }
    // Cache each stage's powers contiguously, using the even powers of the
    // next stage's root.
    let mut half = n / 4;
    while half > 0 {
        let (smaller, larger) = roots.split_at_mut(2 * half);
        for (dest, &power) in smaller[half..].iter_mut().zip(larger.iter().step_by(2)) {
            *dest = power;
        }
        half /= 2;
    }
    roots
}

/// The forward transform is decimation-in-frequency, and the inverse is
/// decimation-in-time. Both can share the bit-reversed frequency order.
fn ntt<const INVERSE: bool>(digits: &mut [u64], roots: &[u64]) {
    let stages = digits.len().ilog2();
    for stage in 0..stages {
        let half = 1 << if INVERSE { stage } else { stages - stage - 1 };
        let width = 2 * half;
        let powers = &roots[half + 1..width];
        for chunk in digits.chunks_exact_mut(width) {
            let (lo, hi) = chunk.split_at_mut(half);
            (lo[0], hi[0]) = (ntt_add(lo[0], hi[0]), ntt_sub(lo[0], hi[0]));
            let pairs = lo[1..].iter_mut().zip(&mut hi[1..]);
            if INVERSE {
                // w^(-j) = -w^(half-j) for the primitive root w of this stage.
                for ((x, y), &power) in pairs.zip(powers.iter().rev()) {
                    let t = ntt_mul(*y, NTT_MODULUS - power);
                    (*x, *y) = (ntt_add(*x, t), ntt_sub(*x, t));
                }
            } else {
                for ((x, y), &power) in pairs.zip(powers) {
                    (*x, *y) = (ntt_add(*x, *y), ntt_mul(ntt_sub(*x, *y), power));
                }
            }
        }
    }
}

fn ntt_convolution(
    a: impl Iterator<Item = u64>,
    b: Option<impl Iterator<Item = u64>>,
    n: usize,
) -> Vec<u64> {
    fn transform(words: impl Iterator<Item = u64>, roots: &[u64]) -> Vec<u64> {
        let mut digits = Vec::with_capacity(roots.len());
        for word in words {
            digits.extend([0, 16, 32, 48].map(|shift| u64::from((word >> shift) as u16)));
        }
        digits.resize(roots.len(), 0);
        ntt::<false>(&mut digits, roots);
        digits
    }

    let roots = ntt_roots(n);
    let mut lhs = transform(a, &roots);
    if let Some(b) = b {
        for (x, y) in lhs.iter_mut().zip(transform(b, &roots)) {
            *x = ntt_mul(*x, y);
        }
    } else {
        for x in &mut lhs {
            *x = ntt_mul(*x, *x);
        }
    }
    ntt::<true>(&mut lhs, &roots);
    lhs
}

fn ntt_scale(n: usize) -> u64 {
    // n * ((p - 1) / n) = -1 mod p.
    NTT_MODULUS - ((NTT_MODULUS - 1) / n as u64)
}

#[inline]
fn ntt_pack_word(digits: [u64; 4], scale: u64, carry: &mut u64) -> u64 {
    let mut word = 0;
    for (i, digit) in digits.into_iter().enumerate() {
        // Normalize the inverse transform. Coefficients are < 2^63 and the carry is
        // much smaller (shifted by 16 bits).
        *carry += ntt_mul(digit, scale);
        word |= u64::from(*carry as u16) << (16 * i);
        *carry >>= 16;
    }
    word
}

#[inline]
fn ntt_into(a: &[u64], b: Option<&[u64]>, out: &mut [u64]) -> Option<usize> {
    let b_len = b.map_or(a.len(), |b| b.len());
    let n = ntt_size(a.len(), b_len)?;
    let len = a.len() + b_len;
    let coefficients = ntt_convolution(a.iter().copied(), b.map(|b| b.iter().copied()), n);
    let mut carry = 0;
    let scale = ntt_scale(n);
    for (word, &digits) in out[..len].iter_mut().zip(coefficients.as_chunks::<4>().0) {
        *word = ntt_pack_word(digits, scale, &mut carry);
    }
    debug_assert_eq!(carry, 0);
    Some(len)
}

/// Transforms wide operands directly from their limb iterators. `None` for `b` squares `a`.
pub(crate) fn wide_ntt(a: &BigUint, b: Option<&BigUint>) -> Option<BigUint> {
    let a = a.iter_u64_digits();
    let b = b.map(BigUint::iter_u64_digits);
    let b_len = b.as_ref().map_or(a.len(), ExactSizeIterator::len);
    let n = ntt_size(a.len(), b_len)?;
    let len = a.len() + b_len;
    let mut coefficients = ntt_convolution(a, b, n);
    let mut carry = 0;
    let scale = ntt_scale(n);
    // All four input digits are read before overwriting an already consumed slot.
    for i in 0..len {
        coefficients[i] = ntt_pack_word(coefficients.as_chunks::<4>().0[i], scale, &mut carry);
    }
    debug_assert_eq!(carry, 0);
    Some(big_from_limbs(&coefficients[..len]))
}

/// Karatsuba squaring: `(lo + B*hi)^2 = lo² + B*(lo² + hi² - (lo-hi)²) + B²*hi²`.
/// All recursion shares one workspace; the outer squares land directly in the result.
fn square_recursive(a: &[u64], out: &mut [u64], scratch: &mut [u64]) {
    if a.len() <= 32 {
        square_schoolbook(a, out);
        return;
    }
    let k = a.len().div_ceil(2);
    let (lo, hi) = a.split_at(k);
    let (z0, z2) = out.split_at_mut(2 * k);
    square_recursive(lo, z0, scratch);
    square_recursive(hi, z2, scratch);
    let (diff, rest) = scratch.split_at_mut(k);
    let (cross, rest) = rest.split_at_mut(2 * k + 1);
    // Normalize the halves before comparing (interior limbs can be zero).
    let normalized = |a: &[u64]| a.iter().rposition(|&word| word != 0).map_or(0, |i| i + 1);
    let (x, y) = (&lo[..normalized(lo)], &hi[..normalized(hi)]);
    let (x, y) = if order(x, y).is_lt() { (y, x) } else { (x, y) };
    sub(x, y, diff);
    cross.fill(0);
    square_recursive(&diff[..x.len()], &mut cross[..2 * x.len()], rest);
    let (mut carry, mut borrow) = (false, false);
    for (i, word) in cross.iter_mut().enumerate() {
        let sum;
        (sum, carry) = z0.get(i).copied().unwrap_or(0)
            .carrying_add(z2.get(i).copied().unwrap_or(0), carry);
        (*word, borrow) = sum.borrowing_sub(*word, borrow);
    }
    debug_assert!(!carry && !borrow);
    let mut carry = false;
    for (i, word) in out[k..].iter_mut().enumerate() {
        if i >= cross.len() && !carry {
            break;
        }
        (*word, carry) = word.carrying_add(cross.get(i).copied().unwrap_or(0), carry);
    }
    debug_assert!(!carry);
}

/// Dedicated 64-bit-limb squaring above the inline storage range.
pub fn wide_square(n: &BigUint) -> BigUint {
    if let Some(square) = wide_ntt(n, None) {
        return square;
    }
    // `num_bigint` exposes a digit iterator, not a native word slice.
    let len = n.iter_u64_digits().len();
    let mut words = vec![0; 7 * len + 64];
    let (input, rest) = words.split_at_mut(len);
    let (out, scratch) = rest.split_at_mut(2 * len);
    for (word, digit) in input.iter_mut().zip(n.iter_u64_digits()) {
        *word = digit;
    }
    square_recursive(input, out, scratch);
    big_from_limbs(out)
}

fn big_from_limbs(out: &[u64]) -> BigUint {
    #[cfg(target_endian = "little")]
    {
        // SAFETY: on little-endian targets each initialized u64 consists of its low then
        // high u32. u64 alignment is sufficient; the resulting slice only borrows `out`.
        BigUint::from_slice(unsafe {
            core::slice::from_raw_parts(out.as_ptr().cast::<u32>(), 2 * out.len())
        })
    }
    #[cfg(target_endian = "big")]
    {
        BigUint::new(out.iter().flat_map(|&x| [x as u32, (x >> 32) as u32]).collect())
    }
}

/// Unsigned remainder of two inline magnitudes (`a > b > 0`) into divisor-width storage.
pub fn remainder(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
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
        if word.is_power_of_two() {
            let shift = word.trailing_zeros();
            for (i, (&limb, dest)) in a.iter().zip(out).enumerate() {
                *dest = (limb >> shift) | a.get(i + 1).copied().unwrap_or(0).unbounded_shl(64 - shift);
            }
            return u128::from(a[0]) & (word - 1) != 0;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squares_match_general_product_across_recursion_boundaries() {
        let mut state = 0x6c80_18df_1b5e_a99d_u64;
        for n in [0, 1, 16, 17, 31, 32, 33, 63, 64, 65, 257, 2048] {
            for pattern in 0..4 {
                let limbs: Vec<u32> = (0..2 * n).map(|i| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    match pattern {
                        0 => u32::MAX,
                        1 if i == 0 || i + 1 == 2 * n => 1,
                        1 => 0,
                        2 => (i % 4) as u32,
                        _ => state as u32,
                    }
                }).collect();
                let x = BigUint::from_slice(&limbs);
                assert_eq!(wide_square(&x), &x * &x, "{n} limbs, pattern {pattern}");
            }
        }
    }
}
