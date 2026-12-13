//! Multiplication and squaring of little-endian 64-bit-limb magnitudes: schoolbook,
//! Karatsuba and Toom-3 recursing within one caller-provided workspace, and a
//! number-theoretic transform for large operands.
//!
//! Operands may carry high zero limbs; products always fill `a.len() + b.len()` limbs.

use core::cmp::Ordering;

use super::magnitude;
use super::ntt;

/// Shorter-operand limbs from which Karatsuba replaces the schoolbook product.
pub(super) const KARATSUBA: usize = 32;
/// Shorter-operand limbs from which Toom-3 replaces Karatsuba.
const TOOM3: usize = 160;
/// Shorter-operand limbs from which the transform replaces Toom-3.
pub(super) const TRANSFORM: usize = if cfg!(target_arch = "x86_64") { 2400 } else { 768 };
/// Limbs from which Karatsuba squaring replaces the schoolbook square, which computes each
/// cross product once.
const KARATSUBA_SQUARE: usize = 32;
/// Limbs from which Toom-3 squaring replaces Karatsuba squaring.
const TOOM3_SQUARE: usize = 200;
/// Limbs from which the transform squares (two transforms per prime instead of three).
pub(super) const TRANSFORM_SQUARE: usize = if cfg!(target_arch = "x86_64") { 1800 } else { 640 };

/// A number-theoretic transform for the largest products.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(test), allow(dead_code, reason = "the transform not selected by `TRANSFORM_KERNEL`"))]
pub(super) enum Transform {
    /// Three primes below 2^62 with one coefficient per limb ([`ntt`]).
    ThreePrime,
    /// The Goldilocks prime with four 16-bit coefficients per limb
    /// ([`magnitude::ntt_into`]).
    Goldilocks,
}

/// The transform [`mul_into`] and [`sqr_into`] use from [`TRANSFORM`] and
/// [`TRANSFORM_SQUARE`] limbs.
pub(super) const TRANSFORM_KERNEL: Transform = Transform::ThreePrime;

/// The transform in use: the one a test selected for its thread.
#[inline]
#[cfg(test)]
fn kernel() -> Transform {
    tests::KERNEL.get()
}

/// The transform in use: [`TRANSFORM_KERNEL`].
#[inline]
#[cfg(not(test))]
const fn kernel() -> Transform {
    TRANSFORM_KERNEL
}

/// Writes `a·b`, or `a²` for `b = None`, by `kernel` into all `a.len() + b.len()` limbs of
/// `out`. Operands are nonempty; the Goldilocks prime falls back to the three primes past its
/// `2^32`-point limit.
pub(super) fn transform(kernel: Transform, a: &[u64], b: Option<&[u64]>, out: &mut [u64]) {
    if kernel == Transform::Goldilocks && magnitude::ntt_into(a, b, out).is_some() {
        return;
    }
    ntt::multiply(a, b, out);
}

/// Workspace limbs that suffice for any product whose longer operand has `n` limbs.
///
/// Karatsuba takes `4⌈n/2⌉ + 1` limbs and recurses on `⌈n/2⌉`; Toom-3 takes `8⌈n/3⌉ + 8` and
/// recurses on `⌈n/3⌉ + 1`; slicing an unbalanced product takes twice the shorter operand.
/// Each stays within `5n + 64` from the Karatsuba threshold up; the transform allocates its
/// own buffers.
pub(super) const fn scratch_len(n: usize) -> usize {
    5 * n + 64
}

/// Largest recursive workspace retained per thread (512 KiB).
const MAX_SCRATCH_CAP: usize = 1 << 16;

std::thread_local! {
    static PRODUCT_SCRATCH: std::cell::Cell<Vec<u64>> = const { std::cell::Cell::new(Vec::new()) };
}

/// Writes `a·b` into all `a.len() + b.len()` limbs of `out` (which need not be zeroed),
/// reusing a thread-local workspace for recursive Karatsuba/Toom-3 products.
pub(super) fn mul_with_scratch(a: &[u64], b: &[u64], out: &mut [u64]) {
    debug_assert_eq!(out.len(), a.len() + b.len());
    if a.is_empty() || b.is_empty() {
        out.fill(0);
        return;
    }
    let m = a.len().min(b.len());
    if m < KARATSUBA {
        magnitude::mul(a, b, out);
        return;
    }
    if m >= TRANSFORM {
        let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
        transform(kernel(), a, Some(b), out);
        return;
    }
    let needed = scratch_len(a.len().max(b.len()));
    let mut scratch = PRODUCT_SCRATCH.with(std::cell::Cell::take);
    if scratch.len() < needed {
        scratch.resize(needed, 0);
    }
    mul_into(a, b, out, &mut scratch[..needed]);
    if scratch.capacity() <= MAX_SCRATCH_CAP {
        PRODUCT_SCRATCH.with(|slot| slot.set(scratch));
    }
}

/// Writes `a²` into all `2·a.len()` limbs of `out` (which need not be zeroed),
/// reusing a thread-local workspace for recursive Karatsuba/Toom-3 squares.
pub(super) fn sqr_with_scratch(a: &[u64], out: &mut [u64]) {
    debug_assert_eq!(out.len(), 2 * a.len());
    let n = a.len();
    if n == 0 {
        return;
    }
    if n < KARATSUBA_SQUARE {
        magnitude::square(a, out);
        return;
    }
    if n >= TRANSFORM_SQUARE {
        transform(kernel(), a, None, out);
        return;
    }
    let needed = scratch_len(n);
    let mut scratch = PRODUCT_SCRATCH.with(std::cell::Cell::take);
    if scratch.len() < needed {
        scratch.resize(needed, 0);
    }
    sqr_into(a, out, &mut scratch[..needed]);
    if scratch.capacity() <= MAX_SCRATCH_CAP {
        PRODUCT_SCRATCH.with(|slot| slot.set(scratch));
    }
}

/// `a·b` in `a.len() + b.len()` limbs.
pub(super) fn multiply(a: &[u64], b: &[u64]) -> Vec<u64> {
    let mut out = vec![0; a.len() + b.len()];
    if !a.is_empty() && !b.is_empty() {
        mul_with_scratch(a, b, &mut out);
    }
    out
}

/// `a²` in `2·a.len()` limbs.
pub(super) fn square(a: &[u64]) -> Vec<u64> {
    let mut out = vec![0; 2 * a.len()];
    if !a.is_empty() {
        sqr_with_scratch(a, &mut out);
    }
    out
}

/// Writes `a·b` into all `a.len() + b.len()` limbs of `out`, which need not be zeroed, with
/// temporaries in `scratch` (at least [`scratch_len`] of the longer operand).
pub(super) fn mul_into(a: &[u64], b: &[u64], out: &mut [u64], scratch: &mut [u64]) {
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    let (n, m) = (a.len(), b.len());
    debug_assert_eq!(out.len(), n + m);
    if m < KARATSUBA {
        magnitude::mul(a, b, out);
    } else if m >= TRANSFORM {
        transform(kernel(), a, Some(b), out);
    } else if m <= n.div_ceil(2) {
        sliced(a, b, out, scratch);
    } else if m >= TOOM3 && m > 2 * n.div_ceil(3) {
        toom3(a, Some(b), out, scratch);
    } else {
        karatsuba(a, Some(b), out, scratch);
    }
}

/// Writes `a²` into all `2·a.len()` limbs of `out`, which need not be zeroed.
pub(super) fn sqr_into(a: &[u64], out: &mut [u64], scratch: &mut [u64]) {
    let n = a.len();
    debug_assert_eq!(out.len(), 2 * n);
    if n < KARATSUBA_SQUARE {
        magnitude::square(a, out);
    } else if n >= TRANSFORM_SQUARE {
        transform(kernel(), a, None, out);
    } else if n >= TOOM3_SQUARE {
        toom3(a, None, out, scratch);
    } else {
        karatsuba(a, None, out, scratch);
    }
}

/// `a·b` for `b` at most half as long as `a`: `b` times successive `b.len()`-limb slices of
/// `a`, each product added at its offset.
fn sliced(a: &[u64], b: &[u64], out: &mut [u64], scratch: &mut [u64]) {
    let m = b.len();
    let (partial, rest) = scratch.split_at_mut(2 * m);
    out.fill(0);
    for (index, slice) in a.chunks(m).enumerate() {
        let partial = &mut partial[..slice.len() + m];
        mul_into(slice, b, partial, rest);
        add_at(out, index * m, partial);
    }
}

/// Subtractive Karatsuba. With `x = x0 + B·x1` (`B = β^h`, `h = ⌈n/2⌉`),
/// `a·b = z0 + B·(z0 + z2 - (a0 - a1)(b0 - b1)) + B²·z2` for `z0 = a0·b0`, `z2 = a1·b1`.
/// The shorter operand must be longer than `h`.
fn karatsuba(a: &[u64], b: Option<&[u64]>, out: &mut [u64], scratch: &mut [u64]) {
    let h = a.len().div_ceil(2);
    let (a0, a1) = a.split_at(h);
    let (diff_a, rest) = scratch.split_at_mut(h);
    let (diff_b, rest) = rest.split_at_mut(h);
    let (cross, rest) = rest.split_at_mut(2 * h + 1);
    let (z0, z2) = out.split_at_mut(2 * h);
    let mut negative = abs_diff(a0, a1, diff_a);
    if let Some(b) = b {
        let (b0, b1) = b.split_at(h);
        mul_into(a0, b0, z0, rest);
        mul_into(a1, b1, z2, rest);
        negative ^= abs_diff(b0, b1, diff_b);
        mul_into(diff_a, diff_b, &mut cross[..2 * h], rest);
    } else {
        sqr_into(a0, z0, rest);
        sqr_into(a1, z2, rest);
        sqr_into(diff_a, &mut cross[..2 * h], rest);
        negative = false;
    }
    // The middle coefficient a0·b1 + a1·b0 is nonnegative and below 2·B².
    cross[2 * h] = 0;
    if negative {
        add_assign(cross, z0);
        add_assign(cross, z2);
    } else {
        let (mut carry, mut borrow) = (false, false);
        let m = z2.len();
        let (c_lo, c_rest) = cross.split_at_mut(m);
        let (c_mid, c_top) = c_rest.split_at_mut(2 * h - m);
        for i in 0..m {
            let sum;
            (sum, carry) = z0[i].carrying_add(z2[i], carry);
            (c_lo[i], borrow) = sum.borrowing_sub(c_lo[i], borrow);
        }
        let z0_hi = &z0[m..2 * h];
        for i in 0..c_mid.len() {
            let sum;
            (sum, carry) = z0_hi[i].carrying_add(0, carry);
            (c_mid[i], borrow) = sum.borrowing_sub(c_mid[i], borrow);
        }
        let sum = u64::from(carry);
        (c_top[0], borrow) = sum.borrowing_sub(0, borrow);
        debug_assert!(!borrow);
    }
    add_at(out, h, cross);
}

/// Toom-3 with evaluation points 0, 1, -1, 2 and ∞. With `x = x0 + B·x1 + B²·x2` (`B = β^k`,
/// `k = ⌈n/3⌉`), the five pointwise products determine the product's coefficients
/// `r0..r4`, all nonnegative. The interpolation is Bodrato's sequence as in GMP's
/// `toom_interpolate_5pts`; only `W(-1)` can be negative, and it is consumed by the first
/// two steps. The shorter operand must be longer than `2k`.
fn toom3(a: &[u64], b: Option<&[u64]>, out: &mut [u64], scratch: &mut [u64]) {
    const fn pieces(x: &[u64], k: usize) -> (&[u64], &[u64], &[u64]) {
        let (x0, rest) = x.split_at(k);
        let (x1, x2) = rest.split_at(k);
        (x0, x1, x2)
    }
    let k = a.len().div_ceil(3);
    let (a0, a1, a2) = pieces(a, k);
    let b = b.map(|b| pieces(b, k));
    let (ea, rest) = scratch.split_at_mut(k + 1);
    let (eb, rest) = rest.split_at_mut(k + 1);
    let (v1, rest) = rest.split_at_mut(2 * k + 2);
    let (vm1, rest) = rest.split_at_mut(2 * k + 2);
    let (v2, rest) = rest.split_at_mut(2 * k + 2);

    // W(1).
    eval_one(a0, a1, a2, ea);
    if let Some((b0, b1, b2)) = b {
        eval_one(b0, b1, b2, eb);
        mul_into(ea, eb, v1, rest);
    } else {
        sqr_into(ea, v1, rest);
    }
    // |W(-1)| and its sign.
    let mut negative = eval_minus_one(a0, a1, a2, ea);
    if let Some((b0, b1, b2)) = b {
        negative ^= eval_minus_one(b0, b1, b2, eb);
        mul_into(ea, eb, vm1, rest);
    } else {
        negative = false;
        sqr_into(ea, vm1, rest);
    }
    // W(2).
    eval_two(a0, a1, a2, ea);
    if let Some((b0, b1, b2)) = b {
        eval_two(b0, b1, b2, eb);
        mul_into(ea, eb, v2, rest);
    } else {
        sqr_into(ea, v2, rest);
    }
    // W(0) and W(∞) land in place, with zeros between them.
    let (low, high) = out.split_at_mut(4 * k);
    let (v0, middle) = low.split_at_mut(2 * k);
    middle.fill(0);
    if let Some((b0, _, b2)) = b {
        mul_into(a0, b0, v0, rest);
        mul_into(a2, b2, high, rest);
    } else {
        sqr_into(a0, v0, rest);
        sqr_into(a2, high, rest);
    }
    let (v0, vinf) = (&*v0, &*high);

    // v2 = (W(2) - W(-1))/3 = r1 + r2 + 3r3 + 5r4
    if negative {
        add_assign(v2, vm1);
    } else {
        sub_assign(v2, vm1);
    }
    divexact_by3(v2);
    // vm1 = (W(1) - W(-1))/2 = r1 + r3
    if negative {
        add_assign(vm1, v1);
    } else {
        rsub_assign(vm1, v1);
    }
    shr1(vm1);
    // v1 = W(1) - W(0) = r1 + r2 + r3 + r4
    sub_assign(v1, v0);
    // v2 = (v2 - v1)/2 = r3 + 2r4
    sub_assign(v2, v1);
    shr1(v2);
    // v1 = v1 - vm1 = r2 + r4
    sub_assign(v1, vm1);
    // v2 = v2 - 2r4 = r3
    sub_assign(v2, vinf);
    sub_assign(v2, vinf);
    // v1 = v1 - r4 = r2
    sub_assign(v1, vinf);
    // vm1 = vm1 - r3 = r1
    sub_assign(vm1, v2);

    add_at(out, k, vm1);
    add_at(out, 2 * k, v1);
    add_at(out, 3 * k, v2);
}

/// `out = x0 + x1 + x2` in `k + 1` limbs.
fn eval_one(x0: &[u64], x1: &[u64], x2: &[u64], out: &mut [u64]) {
    out[..x0.len()].copy_from_slice(x0);
    out[x0.len()..].fill(0);
    add_assign(out, x1);
    add_assign(out, x2);
}

/// `out = |x0 - x1 + x2|` in `k + 1` limbs; whether the value is negative.
fn eval_minus_one(x0: &[u64], x1: &[u64], x2: &[u64], out: &mut [u64]) -> bool {
    out[..x0.len()].copy_from_slice(x0);
    out[x0.len()..].fill(0);
    add_assign(out, x2);
    if compare(out, x1).is_lt() {
        rsub_assign(out, x1);
        true
    } else {
        sub_assign(out, x1);
        false
    }
}

/// `out = x0 + 2·x1 + 4·x2` in `k + 1` limbs.
fn eval_two(x0: &[u64], x1: &[u64], x2: &[u64], out: &mut [u64]) {
    out[..x2.len()].copy_from_slice(x2);
    out[x2.len()..].fill(0);
    double_add(out, x1);
    double_add(out, x0);
}

/// `x = 2x + y`, for a result that fits `x`.
fn double_add(x: &mut [u64], y: &[u64]) {
    let m = x.len().min(y.len());
    let mut shifted_out = 0;
    let mut carry = false;
    let (x_lo, x_hi) = x.split_at_mut(m);
    for i in 0..m {
        let w = x_lo[i];
        let doubled = (w << 1) | shifted_out;
        shifted_out = w >> 63;
        (x_lo[i], carry) = doubled.carrying_add(y[i], carry);
    }
    for word in x_hi {
        let w = *word;
        let doubled = (w << 1) | shifted_out;
        shifted_out = w >> 63;
        (*word, carry) = doubled.carrying_add(0, carry);
    }
    debug_assert!(shifted_out == 0 && !carry);
}

/// Divides by 3 in place a multiple of 3: each quotient limb is the low word times 3^-1
/// (mod 2^64), and the high word of three times it carries into the next.
fn divexact_by3(x: &mut [u64]) {
    const INVERSE: u64 = 0xaaaa_aaaa_aaaa_aaab;
    let mut carry = 0;
    for word in x.iter_mut() {
        let (low, borrow) = word.overflowing_sub(carry);
        let q = low.wrapping_mul(INVERSE);
        *word = q;
        carry = ((u128::from(q) * 3) >> 64) as u64 + u64::from(borrow);
    }
    debug_assert_eq!(carry, 0, "not a multiple of 3");
}

/// Halves an even value in place.
fn shr1(x: &mut [u64]) {
    let mut high = 0;
    for word in x.iter_mut().rev() {
        let low = *word & 1;
        *word = (*word >> 1) | (high << 63);
        high = low;
    }
    debug_assert_eq!(high, 0, "not even");
}

/// `|x - y|` into `out` (`x.len()` limbs, `y` no longer), and whether `x < y`.
fn abs_diff(x: &[u64], y: &[u64], out: &mut [u64]) -> bool {
    out.copy_from_slice(x);
    if compare(x, y).is_lt() {
        rsub_assign(out, y);
        true
    } else {
        sub_assign(out, y);
        false
    }
}

/// Orders two magnitudes of any lengths, high zero limbs included.
pub(super) fn compare(x: &[u64], y: &[u64]) -> Ordering {
    let (x, y) = (trimmed(x), trimmed(y));
    x.len().cmp(&y.len()).then_with(|| x.iter().rev().cmp(y.iter().rev()))
}

/// The magnitude without its high zero limbs.
pub(super) fn trimmed(x: &[u64]) -> &[u64] {
    &x[..x.iter().rposition(|&word| word != 0).map_or(0, |i| i + 1)]
}

/// Drops high zero limbs.
pub(super) fn trim(x: &mut Vec<u64>) {
    let len = trimmed(x).len();
    x.truncate(len);
}

/// `x += y` for `x` at least as long as `y`; the carry out of `x`.
pub(super) fn add_assign(x: &mut [u64], y: &[u64]) -> bool {
    let (low, high) = x.split_at_mut(y.len());
    let mut carry = false;
    let (xc, xr) = low.as_chunks_mut::<4>();
    let (yc, yr) = y.as_chunks::<4>();
    for i in 0..xc.len() {
        let a = xc[i];
        let b = yc[i];
        let (s0, c) = a[0].carrying_add(b[0], carry);
        let (s1, c) = a[1].carrying_add(b[1], c);
        let (s2, c) = a[2].carrying_add(b[2], c);
        let (s3, c) = a[3].carrying_add(b[3], c);
        xc[i] = [s0, s1, s2, s3];
        carry = c;
    }
    for i in 0..xr.len() {
        (xr[i], carry) = xr[i].carrying_add(yr[i], carry);
    }
    if carry {
        for word in high {
            (*word, carry) = word.overflowing_add(1);
            if !carry {
                break;
            }
        }
    }
    carry
}

/// `x -= y` for `x` at least as long as `y`; the borrow out of `x` (set when `x < y`).
pub(super) fn sub_assign(x: &mut [u64], y: &[u64]) -> bool {
    let (y, excess) = y.split_at(y.len().min(x.len()));
    debug_assert!(excess.iter().all(|&word| word == 0));
    let (low, high) = x.split_at_mut(y.len());
    let mut borrow = false;
    let (xc, xr) = low.as_chunks_mut::<4>();
    let (yc, yr) = y.as_chunks::<4>();
    for i in 0..xc.len() {
        let a = xc[i];
        let b = yc[i];
        let (d0, br) = a[0].borrowing_sub(b[0], borrow);
        let (d1, br) = a[1].borrowing_sub(b[1], br);
        let (d2, br) = a[2].borrowing_sub(b[2], br);
        let (d3, br) = a[3].borrowing_sub(b[3], br);
        xc[i] = [d0, d1, d2, d3];
        borrow = br;
    }
    for i in 0..xr.len() {
        (xr[i], borrow) = xr[i].borrowing_sub(yr[i], borrow);
    }
    if borrow {
        for word in high {
            (*word, borrow) = word.overflowing_sub(1);
            if !borrow {
                break;
            }
        }
    }
    borrow
}

/// `x = y - x` for `y` (read as zero past its end) no smaller than `x`.
fn rsub_assign(x: &mut [u64], y: &[u64]) {
    let m = x.len().min(y.len());
    let mut borrow = false;
    let (x_lo, x_hi) = x.split_at_mut(m);
    let (xc, xr) = x_lo.as_chunks_mut::<4>();
    let (yc, yr) = y[..m].as_chunks::<4>();
    for i in 0..xc.len() {
        let a = yc[i];
        let b = xc[i];
        let (d0, br) = a[0].borrowing_sub(b[0], borrow);
        let (d1, br) = a[1].borrowing_sub(b[1], br);
        let (d2, br) = a[2].borrowing_sub(b[2], br);
        let (d3, br) = a[3].borrowing_sub(b[3], br);
        xc[i] = [d0, d1, d2, d3];
        borrow = br;
    }
    for i in 0..xr.len() {
        (xr[i], borrow) = yr[i].borrowing_sub(xr[i], borrow);
    }
    for word in x_hi {
        (*word, borrow) = 0_u64.borrowing_sub(*word, borrow);
    }
    debug_assert!(!borrow && y.get(x.len()..).is_none_or(|rest| rest.iter().all(|&word| word == 0)));
}

/// `out += value·β^offset` for a sum that fits `out`; limbs of `value` past `out` are zero.
pub(super) fn add_at(out: &mut [u64], offset: usize, value: &[u64]) {
    let room = out.len() - offset;
    let (value, excess) = value.split_at(value.len().min(room));
    debug_assert!(excess.iter().all(|&word| word == 0));
    let carry = add_assign(&mut out[offset..], value);
    debug_assert!(!carry, "the sum overflows its limbs");
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use num_bigint::BigUint;
    use std::cell::Cell;

    std::thread_local! {
        /// The transform this test thread's products use.
        pub(in super::super) static KERNEL: Cell<Transform> = const { Cell::new(TRANSFORM_KERNEL) };
    }

    /// A deterministic xorshift stream.
    pub(in super::super) struct Words(pub u64);

    impl Words {
        pub(in super::super) fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// `len` limbs of a pattern: random, all ones, a lone high bit (a power of two),
        /// sparse, or random words with runs of zero and all-ones limbs.
        pub(in super::super) fn limbs(&mut self, len: usize, pattern: usize) -> Vec<u64> {
            let mut out: Vec<u64> = (0..len)
                .map(|i| match pattern {
                    0 => self.next(),
                    1 => u64::MAX,
                    2 => u64::from(i + 1 == len) << 63,
                    3 if i == 0 || i + 1 == len => 1,
                    3 => 0,
                    _ => match self.next() % 5 {
                        0 => 0,
                        1 => u64::MAX,
                        _ => self.next(),
                    },
                })
                .collect();
            if let Some(top) = out.last_mut() {
                *top = (*top).max(1);
            }
            out
        }
    }

    pub(in super::super) fn big(words: &[u64]) -> BigUint {
        words.iter().rev().fold(BigUint::ZERO, |value, &word| (value << 64_usize) + word)
    }

    #[test]
    fn products_match_the_backend_across_every_threshold() {
        let mut words = Words(0x2545_f491_4f6c_dd1d);
        let sizes = [
            1, 2, 3, 31, 32, 33, 47, 64, 95, 159, 160, 161, 199, 200, 201, 250, 481, 639, 640,
            767, 768, 1199, 1200, 1201, 1537, 3000,
        ];
        for &n in &sizes {
            for pattern in 0..5 {
                let a = words.limbs(n, pattern);
                let want = big(&a) * big(&a);
                assert_eq!(big(&square(&a)), want, "square {n} pattern {pattern}");
                for &m in sizes.iter().filter(|&&m| m <= n) {
                    let b = words.limbs(m, (pattern + m) % 5);
                    let want = big(&a) * big(&b);
                    assert_eq!(big(&multiply(&a, &b)), want, "{n}x{m} pattern {pattern}");
                    assert_eq!(big(&multiply(&b, &a)), want, "{m}x{n} pattern {pattern}");
                }
            }
        }
    }

    #[test]
    fn each_algorithm_is_exact_outside_its_dispatch_range() {
        let mut words = Words(0x9e37_79b9_7f4a_7c15);
        for n in [5, 6, 7, 9, 16, 40, 100, 300] {
            for pattern in 0..5 {
                let a = words.limbs(n, pattern);
                let mut scratch = vec![0; scratch_len(n)];
                for m in [n, n - 1, n.div_ceil(3) * 2 + 1] {
                    let b = words.limbs(m, (pattern + 1) % 5);
                    let want = big(&a) * big(&b);
                    let mut out = vec![u64::MAX; n + m];
                    if m > n.div_ceil(3) * 2 {
                        toom3(&a, Some(&b), &mut out, &mut scratch);
                        assert_eq!(big(&out), want, "toom3 {n}x{m} pattern {pattern}");
                    }
                    out.fill(u64::MAX);
                    karatsuba(&a, Some(&b), &mut out, &mut scratch);
                    assert_eq!(big(&out), want, "karatsuba {n}x{m} pattern {pattern}");
                    out.fill(u64::MAX);
                    ntt::multiply(&a, Some(&b), &mut out);
                    assert_eq!(big(&out), want, "transform {n}x{m} pattern {pattern}");
                }
                let want = big(&a) * big(&a);
                let mut out = vec![u64::MAX; 2 * n];
                toom3(&a, None, &mut out, &mut scratch);
                assert_eq!(big(&out), want, "toom3 square {n} pattern {pattern}");
                out.fill(u64::MAX);
                karatsuba(&a, None, &mut out, &mut scratch);
                assert_eq!(big(&out), want, "karatsuba square {n} pattern {pattern}");
                out.fill(u64::MAX);
                ntt::multiply(&a, None, &mut out);
                assert_eq!(big(&out), want, "transform square {n} pattern {pattern}");
            }
        }
    }

    #[test]
    fn transform_carries_maximal_coefficients_at_both_length_families() {
        // All-ones operands make every convolution coefficient as large as it can be.
        for kernel in [Transform::ThreePrime, Transform::Goldilocks] {
            for (n, m) in [(1, 1), (3, 2), (6, 6), (767, 767), (768, 769), (1024, 1024), (4096, 2049)] {
                let (a, b) = (vec![u64::MAX; n], vec![u64::MAX; m]);
                let mut out = vec![0; n + m];
                transform(kernel, &a, Some(&b), &mut out);
                assert_eq!(big(&out), big(&a) * big(&b), "{kernel:?} {n}x{m}");
                let mut out = vec![0; 2 * n];
                transform(kernel, &a, None, &mut out);
                assert_eq!(big(&out), big(&a) * big(&a), "{kernel:?} {n}²");
            }
        }
    }

    #[test]
    fn both_transforms_are_exact_through_the_dispatcher() {
        let mut words = Words(0x6a09_e667_f3bc_c909);
        for kernel in [Transform::ThreePrime, Transform::Goldilocks] {
            KERNEL.set(kernel);
            for (n, m) in [(TRANSFORM, TRANSFORM), (2049, 1300), (3072, 3072), (5000, 2600)] {
                for pattern in [0, 1, 4] {
                    let (a, b) = (words.limbs(n, pattern), words.limbs(m, pattern));
                    assert_eq!(big(&multiply(&a, &b)), big(&a) * big(&b), "{kernel:?} {n}x{m}");
                    assert_eq!(big(&square(&a)), big(&a) * big(&a), "{kernel:?} {n}²");
                    let mut out = vec![u64::MAX; n + m];
                    transform(kernel, &a, Some(&b), &mut out);
                    assert_eq!(big(&out), big(&a) * big(&b), "{kernel:?} transform {n}x{m}");
                }
            }
        }
        KERNEL.set(TRANSFORM_KERNEL);
    }

    /// The best of repeated runs in milliseconds: at least one, more while under half a second.
    fn best(mut f: impl FnMut()) -> f64 {
        use std::time::Instant;
        let mut best = f64::MAX;
        let start = Instant::now();
        let mut runs = 0;
        while runs < 1 || (start.elapsed().as_secs_f64() < 0.5 && runs < 100) {
            let t = Instant::now();
            f();
            best = best.min(t.elapsed().as_secs_f64() * 1e3);
            runs += 1;
        }
        best
    }

    /// The transform comparison and scaling table (`kernel_scaling`, ignored; run it with
    /// `--ignored --nocapture` in release).
    #[test]
    #[ignore = "timing report, not a check"]
    fn kernel_scaling() {
        use core::hint::black_box;
        let mut words = Words(7);
        let kernels = [Transform::ThreePrime, Transform::Goldilocks];
        println!("limbs | num-bigint mul | three-prime mul | goldilocks mul | three-prime square | goldilocks square");
        for n in [1000, 2000, 4000, 8000, 16000, 64000] {
            let (a, b) = (words.limbs(n, 0), words.limbs(n, 0));
            let (x, y) = (big(&a), big(&b));
            let mut out = vec![0; 2 * n];
            let backend = best(|| drop(black_box(&x * &y)));
            let [three, gold] = kernels.map(|kernel| best(|| transform(kernel, &a, Some(&b), &mut out)));
            let [three_sq, gold_sq] = kernels.map(|kernel| best(|| transform(kernel, &a, None, &mut out)));
            println!("{n} | {backend:.3} | {three:.3} | {gold:.3} | {three_sq:.3} | {gold_sq:.3}");
        }
        println!("divisor limbs | num-bigint 2n/n | three-prime 2n/n | goldilocks 2n/n");
        for n in [1000, 2000, 4000, 8000, 16000, 64000] {
            let (a, b) = (words.limbs(2 * n, 0), words.limbs(n, 0));
            let (x, y) = (big(&a), big(&b));
            let backend = best(|| drop(black_box(num_integer::Integer::div_rem(&x, &y))));
            let [three, gold] = kernels.map(|kernel| {
                KERNEL.set(kernel);
                best(|| drop(black_box(super::super::division::divide(&a, &b))))
            });
            println!("{n} | {backend:.3} | {three:.3} | {gold:.3}");
        }
        println!("limbs | num-bigint str | three-prime str | goldilocks str | num-bigint parse | three-prime parse | goldilocks parse");
        for n in [1000, 2000, 4000, 8000, 16000, 64000] {
            let a = words.limbs(n, 0);
            let x = big(&a);
            let text = x.to_str_radix(10);
            let backend = best(|| drop(black_box(x.to_str_radix(10))));
            let parse = best(|| drop(black_box(BigUint::parse_bytes(text.as_bytes(), 10))));
            let [three, gold] = kernels.map(|kernel| {
                KERNEL.set(kernel);
                best(|| drop(black_box(super::super::decimal::to_decimal(&a))))
            });
            let [three_parse, gold_parse] = kernels.map(|kernel| {
                KERNEL.set(kernel);
                best(|| drop(black_box(super::super::decimal::parse_decimal(text.as_bytes()))))
            });
            println!("{n} | {backend:.3} | {three:.3} | {gold:.3} | {parse:.3} | {three_parse:.3} | {gold_parse:.3}");
        }
        KERNEL.set(TRANSFORM_KERNEL);
    }

    /// Crossovers between the product algorithms and of division, for the thresholds
    /// (`kernel_thresholds`, ignored; run it with `--ignored --nocapture` in release).
    #[test]
    #[ignore = "timing report, not a check"]
    fn kernel_thresholds() {
        use core::hint::black_box;
        let mut words = Words(11);
        println!(
            "limbs | num-bigint | schoolbook | karatsuba | toom3 | three-prime | goldilocks | sq schoolbook | sq karatsuba | sq toom3 | sq three-prime | sq goldilocks"
        );
        for n in [16, 24, 32, 48, 64, 96, 128, 160, 200, 256, 384, 512, 768, 1000, 1200, 1500, 2000, 3000] {
            let (a, b) = (words.limbs(n, 0), words.limbs(n, 0));
            let (x, y) = (big(&a), big(&b));
            let mut out = vec![0; 2 * n];
            let mut scratch = vec![0; scratch_len(n)];
            let backend = best(|| drop(black_box(&x * &y)));
            let school = best(|| {
                out.fill(0);
                magnitude::mul(&a, &b, &mut out);
            });
            let kara = best(|| karatsuba(&a, Some(&b), &mut out, &mut scratch));
            let toom = best(|| toom3(&a, Some(&b), &mut out, &mut scratch));
            let three = best(|| transform(Transform::ThreePrime, &a, Some(&b), &mut out));
            let gold = best(|| transform(Transform::Goldilocks, &a, Some(&b), &mut out));
            let sq_school = best(|| {
                magnitude::square(&a, &mut out);
            });
            let sq_kara = best(|| karatsuba(&a, None, &mut out, &mut scratch));
            let sq_toom = best(|| toom3(&a, None, &mut out, &mut scratch));
            let sq_three = best(|| transform(Transform::ThreePrime, &a, None, &mut out));
            let sq_gold = best(|| transform(Transform::Goldilocks, &a, None, &mut out));
            println!(
                "{n} | {backend:.4} | {school:.4} | {kara:.4} | {toom:.4} | {three:.4} | {gold:.4} | {sq_school:.4} | {sq_kara:.4} | {sq_toom:.4} | {sq_three:.4} | {sq_gold:.4}"
            );
        }
        println!("divisor limbs | quotient limbs | num-bigint | x2");
        for (n, len) in [(64, 64), (100, 100), (200, 200), (500, 500), (1000, 1000), (2000, 2000), (2000, 100), (5000, 300), (5000, 2000), (5000, 20000)] {
            let (a, b) = (words.limbs(n + len, 0), words.limbs(n, 0));
            let (x, y) = (big(&a), big(&b));
            let backend = best(|| drop(black_box(num_integer::Integer::div_rem(&x, &y))));
            let ours = best(|| drop(black_box(super::super::division::divide(&a, &b))));
            println!("{n} | {len} | {backend:.4} | {ours:.4}");
        }
    }
}
