//! Word arithmetic on inline magnitudes, fast cases of large-integer division, and the bridge
//! from `num-bigint` values to x2's multiplication, division, power and decimal kernels.

use core::cmp::Ordering;
use core::hint::cold_path;

use num_bigint::{BigInt as Integer, BigUint, Sign};

use super::{MEDIUM_LIMBS, decimal, division, product};

/// Compares normalized, little-endian magnitudes.
pub fn order(a: &[u64], b: &[u64]) -> Ordering {
    a.len()
        .cmp(&b.len())
        .then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

/// Adds two magnitudes into caller-provided scratch of at least `add_capacity(a, b)` limbs.
#[inline(always)]
pub fn add(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    let (m, n) = (b.len(), a.len());
    let (low, high) = out[..n].split_at_mut(m);
    let (a_low, a_high) = a.split_at(m);
    let mut carry = false;
    let (low_chunks, low_rem) = low.as_chunks_mut::<4>();
    let (a_chunks, a_rem) = a_low.as_chunks::<4>();
    let (b_chunks, b_rem) = b.as_chunks::<4>();
    for i in 0..low_chunks.len() {
        let ac = a_chunks[i];
        let bc = b_chunks[i];
        let (s0, c) = ac[0].carrying_add(bc[0], carry);
        let (s1, c) = ac[1].carrying_add(bc[1], c);
        let (s2, c) = ac[2].carrying_add(bc[2], c);
        let (s3, c) = ac[3].carrying_add(bc[3], c);
        low_chunks[i] = [s0, s1, s2, s3];
        carry = c;
    }
    for i in 0..low_rem.len() {
        (low_rem[i], carry) = a_rem[i].carrying_add(b_rem[i], carry);
    }
    let mut j = 0;
    while j < n - m && carry {
        (high[j], carry) = a_high[j].overflowing_add(1);
        j += 1;
    }
    if j < n - m {
        copy_words(&mut high[j..], &a_high[j..]);
    }
    if carry {
        out[n] = 1;
    }
    n + usize::from(carry)
}

/// Adds `b` into `dst[..a_len]` in place (`dst.len() >= add_capacity(&dst[..a_len], b)`).
#[inline(always)]
pub(crate) fn add_inplace(dst: &mut [u64], a_len: usize, b: &[u64]) -> usize {
    let b_len = b.len();
    let m = a_len.min(b_len);
    let n = a_len.max(b_len);
    let mut carry = false;
    let (d_chunks, d_rem) = dst[..m].as_chunks_mut::<4>();
    let (b_chunks, b_rem) = b[..m].as_chunks::<4>();
    for i in 0..d_chunks.len() {
        let dc = d_chunks[i];
        let bc = b_chunks[i];
        let (s0, c) = dc[0].carrying_add(bc[0], carry);
        let (s1, c) = dc[1].carrying_add(bc[1], c);
        let (s2, c) = dc[2].carrying_add(bc[2], c);
        let (s3, c) = dc[3].carrying_add(bc[3], c);
        d_chunks[i] = [s0, s1, s2, s3];
        carry = c;
    }
    for i in 0..d_rem.len() {
        (d_rem[i], carry) = d_rem[i].carrying_add(b_rem[i], carry);
    }
    let mut i = m;
    if a_len >= b_len {
        while i < n && carry {
            (dst[i], carry) = dst[i].overflowing_add(1);
            i += 1;
        }
    } else {
        while i < n && carry {
            (dst[i], carry) = b[i].overflowing_add(1);
            i += 1;
        }
        if i < n {
            copy_words(&mut dst[i..n], &b[i..n]);
        }
    }
    if carry {
        dst[n] = 1;
    }
    n + usize::from(carry)
}

/// Subtracts normalized `b` from `a` (which must be at least as large, so no longer) into
/// the first `a.len()` limbs of `out`.
#[inline]
pub fn sub(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let (m, n) = (b.len(), a.len());
    let (low, high) = out[..n].split_at_mut(m);
    let (a_low, a_high) = a.split_at(m);
    let mut borrow = false;
    for i in 0..m {
        (low[i], borrow) = a_low[i].borrowing_sub(b[i], borrow);
    }
    for i in 0..n - m {
        (high[i], borrow) = a_high[i].overflowing_sub(u64::from(borrow));
    }
    debug_assert!(!borrow);
    a.len()
}

/// Replaces the magnitude `out[..len]` with `b - out[..len]` (`b` at least as large), in
/// all `b.len()` limbs of `out`; the limbs of `out` past `len` are read as zero.
pub fn sub_from(b: &[u64], out: &mut [u64], len: usize) -> usize {
    let out = &mut out[..b.len()];
    let mut borrow = false;
    for index in 0..b.len() {
        let y = if index < len { out[index] } else { 0 };
        (out[index], borrow) = b[index].borrowing_sub(y, borrow);
    }
    debug_assert!(!borrow);
    b.len()
}

/// A bitwise operator on two's-complement integers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bitwise {
    And,
    Or,
    Xor,
}


/// `dst[i] = a[i] & b[i]` across equal-length slices without per-element bounds checks.
#[inline(always)]
pub(crate) fn and_words(dst: &mut [u64], a: &[u64], b: &[u64]) {
    let n = dst.len();
    let (dst, a, b) = (&mut dst[..n], &a[..n], &b[..n]);
    for i in 0..n {
        dst[i] = a[i] & b[i];
    }
}

/// `dst[i] = a[i] | b[i]` across equal-length slices without per-element bounds checks.
#[inline(always)]
pub(crate) fn or_words(dst: &mut [u64], a: &[u64], b: &[u64]) {
    let n = dst.len();
    let (dst, a, b) = (&mut dst[..n], &a[..n], &b[..n]);
    for i in 0..n {
        dst[i] = a[i] | b[i];
    }
}

/// `dst[i] = a[i] ^ b[i]` across equal-length slices without per-element bounds checks.
#[inline(always)]
pub(crate) fn xor_words(dst: &mut [u64], a: &[u64], b: &[u64]) {
    let n = dst.len();
    let (dst, a, b) = (&mut dst[..n], &a[..n], &b[..n]);
    for i in 0..n {
        dst[i] = a[i] ^ b[i];
    }
}

/// `dst[i] = keep[i] & !clear[i]` across equal-length slices without per-element bounds checks.
#[inline(always)]
pub(crate) fn andnot_words(dst: &mut [u64], keep: &[u64], clear: &[u64]) {
    let n = dst.len();
    let (dst, keep, clear) = (&mut dst[..n], &keep[..n], &clear[..n]);
    for i in 0..n {
        dst[i] = keep[i] & !clear[i];
    }
}

/// `dst[i] &= other[i]` across equal-length slices without per-element bounds checks.
#[inline(always)]
pub(crate) fn and_words_inplace(dst: &mut [u64], other: &[u64]) {
    let n = dst.len();
    let (dst, other) = (&mut dst[..n], &other[..n]);
    for i in 0..n {
        dst[i] &= other[i];
    }
}

/// `dst[i] |= other[i]` across equal-length slices without per-element bounds checks.
#[inline(always)]
pub(crate) fn or_words_inplace(dst: &mut [u64], other: &[u64]) {
    let n = dst.len();
    let (dst, other) = (&mut dst[..n], &other[..n]);
    for i in 0..n {
        dst[i] |= other[i];
    }
}

/// `dst[i] ^= other[i]` across equal-length slices without per-element bounds checks.
#[inline(always)]
pub(crate) fn xor_words_inplace(dst: &mut [u64], other: &[u64]) {
    let n = dst.len();
    let (dst, other) = (&mut dst[..n], &other[..n]);
    for i in 0..n {
        dst[i] ^= other[i];
    }
}

/// Copies `src` into `dst` (same length) in 4-word chunks, avoiding a dynamic library call
/// (`_platform_memmove`) on short inline magnitudes.
#[inline(always)]
pub(crate) fn copy_words(dst: &mut [u64], src: &[u64]) {
    debug_assert_eq!(dst.len(), src.len());
    let mut rem = src.len();
    let mut s = src.as_ptr();
    let mut d = dst.as_mut_ptr();
    while rem >= 4 {
        // SAFETY: `rem <= src.len() == dst.len()` and slices do not overlap.
        unsafe {
            d.cast::<[u64; 4]>().write(s.cast::<[u64; 4]>().read());
            s = s.add(4);
            d = d.add(4);
        }
        rem -= 4;
    }
    while rem > 0 {
        // SAFETY: `rem >= 1` within both slices.
        unsafe {
            d.write(s.read());
            s = s.add(1);
            d = d.add(1);
        }
        rem -= 1;
    }
}

/// `a + 1` for a normalized magnitude `a` into `out` (at least `add_one_capacity(a)` limbs).
#[inline(always)]
pub fn add_one(a: &[u64], out: &mut [u64]) -> usize {
    let n = a.len();
    if n == 0 {
        out[0] = 1;
        return 1;
    }
    if a[0] != u64::MAX {
        out[0] = a[0] + 1;
        copy_words(&mut out[1..n], &a[1..n]);
        return n;
    }
    let mut i = 0;
    while i < n && a[i] == u64::MAX {
        out[i] = 0;
        i += 1;
    }
    if i < n {
        out[i] = a[i] + 1;
        copy_words(&mut out[i + 1..n], &a[i + 1..n]);
        n
    } else {
        out[n] = 1;
        n + 1
    }
}

/// Upper bound on limb count of `a + 1` for normalized `a`.
#[inline(always)]
pub const fn add_one_capacity(a: &[u64]) -> usize {
    match a.last() {
        None => 1,
        Some(&top) => a.len() + (top == u64::MAX) as usize,
    }
}

/// `a - 1` for a normalized nonzero magnitude `a` into `out[..a.len()]`.
#[inline(always)]
pub fn sub_one(a: &[u64], out: &mut [u64]) -> usize {
    let n = a.len();
    debug_assert!(n > 0);
    if a[0] != 0 {
        out[0] = a[0] - 1;
        copy_words(&mut out[1..n], &a[1..n]);
        return n;
    }
    let mut i = 0;
    while a[i] == 0 {
        out[i] = u64::MAX;
        i += 1;
    }
    out[i] = a[i] - 1;
    copy_words(&mut out[i + 1..n], &a[i + 1..n]);
    n
}

/// Upper bound on limb count of `a + b` for normalized magnitudes.
#[inline(always)]
pub const fn add_capacity(a: &[u64], b: &[u64]) -> usize {
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    let n = a.len();
    if n == 0 {
        return 0;
    }
    let can_carry = if b.len() == n {
        a[n - 1] >= u64::MAX - b[n - 1]
    } else {
        a[n - 1] == u64::MAX
    };
    n + can_carry as usize
}


/// `(-a) & (-b) = -(((a - 1) | (b - 1)) + 1)` for normalized `a >= 1`, `b >= 1`.
#[cold]
pub(crate) fn bitwise_and_neg_neg(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    let (m, n) = (b.len(), a.len());
    let (mut borrow_a, mut borrow_b, mut carry) = (true, true, true);
    let mut i = 0;
    while i < m && (borrow_a || borrow_b || carry) {
        let (x, ba) = a[i].overflowing_sub(u64::from(borrow_a));
        let (y, bb) = b[i].overflowing_sub(u64::from(borrow_b));
        borrow_a = ba;
        borrow_b = bb;
        (out[i], carry) = (x | y).overflowing_add(u64::from(carry));
        i += 1;
    }
    if i < m {
        for j in i..m {
            out[j] = a[j] | b[j];
        }
        copy_words(&mut out[m..n], &a[m..n]);
        return n;
    }
    debug_assert!(!borrow_b);
    while i < n && (borrow_a || carry) {
        let (x, ba) = a[i].overflowing_sub(u64::from(borrow_a));
        borrow_a = ba;
        (out[i], carry) = x.overflowing_add(u64::from(carry));
        i += 1;
    }
    if i < n {
        copy_words(&mut out[i..n], &a[i..n]);
        return n;
    }
    debug_assert!(!borrow_a);
    if carry {
        out[n] = 1;
        n + 1
    } else {
        n
    }
}

/// `a | (-b) = -(((b - 1) & !a) + 1)` for normalized `a >= 0`, `b >= 1`, with `k` the first
/// nonzero limb of `b`, into `out[..n]` where `n <= b.len()` and `n > k` unless caller handles
/// trimming.
#[inline(always)]
pub(crate) fn bitwise_or_pos_neg_n(a: &[u64], b: &[u64], k: usize, n: usize, out: &mut [u64]) -> usize {
    let mut carry = true;
    for i in 0..k {
        let ai = a.get(i).copied().unwrap_or(0);
        (out[i], carry) = (!ai).overflowing_add(u64::from(carry));
    }
    let ak = a.get(k).copied().unwrap_or(0);
    // `b[k] >= 1`, so `(b[k] - 1) & !ak <= u64::MAX - 1`; adding `carry` cannot overflow.
    out[k] = ((b[k] - 1) & !ak) + u64::from(carry);
    let m = a.len().min(n);
    if m > k + 1 {
        andnot_words(&mut out[k + 1..m], &b[k + 1..m], &a[k + 1..m]);
    }
    let tail = m.max(k + 1);
    if n > tail {
        copy_words(&mut out[tail..n], &b[tail..n]);
    }
    n
}

/// `(-a) | (-b) = -(((a - 1) & (b - 1)) + 1)` for normalized `a >= 1`, `b >= 1`.
#[cold]
pub(crate) fn bitwise_or_neg_neg(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let n = a.len().min(b.len());
    let (mut borrow_a, mut borrow_b, mut carry) = (true, true, true);
    let mut i = 0;
    while i < n && (borrow_a || borrow_b || carry) {
        let (x, ba) = a[i].overflowing_sub(u64::from(borrow_a));
        let (y, bb) = b[i].overflowing_sub(u64::from(borrow_b));
        borrow_a = ba;
        borrow_b = bb;
        (out[i], carry) = (x & y).overflowing_add(u64::from(carry));
        i += 1;
    }
    debug_assert!(!carry);
    for j in i..n {
        out[j] = a[j] & b[j];
    }
    n
}

/// `a ^ (-b) = -((a ^ (b - 1)) + 1)` for normalized `a >= 0`, `b >= 1`.
#[inline(always)]
pub(crate) fn bitwise_xor_pos_neg(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    if b == [1] {
        return add_one(a, out);
    }
    let m = a.len().min(b.len());
    let n = a.len().max(b.len());
    let (mut borrow_b, mut carry) = (true, true);
    let mut i = 0;
    while i < m && (borrow_b || carry) {
        let (y, bb) = b[i].overflowing_sub(u64::from(borrow_b));
        borrow_b = bb;
        (out[i], carry) = (a[i] ^ y).overflowing_add(u64::from(carry));
        i += 1;
    }
    if i < m {
        for j in i..m {
            out[j] = a[j] ^ b[j];
        }
        i = m;
    }
    if a.len() > m {
        debug_assert!(!borrow_b);
        while i < n && carry {
            (out[i], carry) = a[i].overflowing_add(1);
            i += 1;
        }
        if i < n {
            copy_words(&mut out[i..n], &a[i..n]);
            return n;
        }
    } else if b.len() > m {
        while i < n && (borrow_b || carry) {
            let (y, bb) = b[i].overflowing_sub(u64::from(borrow_b));
            borrow_b = bb;
            (out[i], carry) = y.overflowing_add(u64::from(carry));
            i += 1;
        }
        if i < n {
            copy_words(&mut out[i..n], &b[i..n]);
            return n;
        }
    }
    if carry {
        out[n] = 1;
        n + 1
    } else {
        n
    }
}

/// `(-a) ^ (-b) = (a - 1) ^ (b - 1)` for normalized `a >= 1`, `b >= 1`.
#[inline(always)]
pub(crate) fn bitwise_xor_neg_neg(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    if b == [1] {
        return sub_one(a, out);
    }
    let (m, n) = (b.len(), a.len());
    let (mut borrow_a, mut borrow_b) = (true, true);
    let mut i = 0;
    while i < m && (borrow_a || borrow_b) {
        let (x, ba) = a[i].overflowing_sub(u64::from(borrow_a));
        let (y, bb) = b[i].overflowing_sub(u64::from(borrow_b));
        borrow_a = ba;
        borrow_b = bb;
        out[i] = x ^ y;
        i += 1;
    }
    if i < m {
        for j in i..m {
            out[j] = a[j] ^ b[j];
        }
        copy_words(&mut out[m..n], &a[m..n]);
        return n;
    }
    debug_assert!(!borrow_b);
    while i < n && borrow_a {
        let (x, ba) = a[i].overflowing_sub(1);
        borrow_a = ba;
        out[i] = x;
        i += 1;
    }
    if i < n {
        copy_words(&mut out[i..n], &a[i..n]);
    }
    n
}

/// `((b & !a) + 1)` for normalized `a >= 0, b >= 1`, writing `out[..n]` (and `out[n] = 1` if
/// carry overflows `n`), where `n <= b.len()`. Returns the limb count written.
#[inline(always)]
pub(crate) fn bitwise_orn_pos_pos_n(a: &[u64], b: &[u64], n: usize, out: &mut [u64]) -> usize {
    let m = a.len().min(n);
    let mut carry = true;
    let mut i = 0;
    while i < m && carry {
        (out[i], carry) = (b[i] & !a[i]).overflowing_add(1);
        i += 1;
    }
    if i < m {
        andnot_words(&mut out[i..m], &b[i..m], &a[i..m]);
        if n > m {
            copy_words(&mut out[m..n], &b[m..n]);
        }
        return n;
    }
    while i < n && carry {
        (out[i], carry) = b[i].overflowing_add(1);
        i += 1;
    }
    if i < n {
        copy_words(&mut out[i..n], &b[i..n]);
        return n;
    }
    if carry {
        out[n] = 1;
        n + 1
    } else {
        n
    }
}

/// `a | (b - 1)` for normalized `a >= 0, b >= 1`, with `k` the first nonzero limb of `b`,
/// into `out[..max(a.len(), b.len())]`.
#[inline(always)]
pub(crate) fn bitwise_orn_pos_neg(a: &[u64], b: &[u64], k: usize, out: &mut [u64]) -> usize {
    let n = a.len().max(b.len());
    if k > 0 {
        out[..k].fill(u64::MAX);
    }
    let ak = a.get(k).copied().unwrap_or(0);
    out[k] = ak | (b[k] - 1);
    let m = a.len().min(b.len());
    if m > k + 1 {
        or_words(&mut out[k + 1..m], &a[k + 1..m], &b[k + 1..m]);
    }
    let tail = m.max(k + 1);
    if a.len() > tail {
        copy_words(&mut out[tail..a.len()], &a[tail..]);
    } else if b.len() > tail {
        copy_words(&mut out[tail..b.len()], &b[tail..]);
    }
    n
}

/// `(((a - 1) & b) + 1)` for normalized `a >= 1, b >= 1`, into `out[..(b.len() + 1).min(a.len())]`.
#[cold]
pub(crate) fn bitwise_orn_neg_pos(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let m = a.len().min(b.len());
    let (mut borrow_a, mut carry) = (true, true);
    let mut i = 0;
    while i < m && (borrow_a || carry) {
        let (x, ba) = a[i].overflowing_sub(u64::from(borrow_a));
        borrow_a = ba;
        (out[i], carry) = (x & b[i]).overflowing_add(u64::from(carry));
        i += 1;
    }
    for j in i..m {
        out[j] = a[j] & b[j];
    }
    if carry {
        out[m] = 1;
        m + 1
    } else {
        m
    }
}

/// `(((a - 1) & !(b - 1)) + 1)` for normalized `a >= 1, b >= 1`, into `out[..a.len()]`.
#[cold]
pub(crate) fn bitwise_orn_neg_neg(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let n = a.len();
    let m = b.len().min(n);
    let (mut borrow_a, mut borrow_b, mut carry) = (true, true, true);
    let mut i = 0;
    while i < m && (borrow_a || borrow_b || carry) {
        let (x, ba) = a[i].overflowing_sub(u64::from(borrow_a));
        let (y, bb) = b[i].overflowing_sub(u64::from(borrow_b));
        borrow_a = ba;
        borrow_b = bb;
        (out[i], carry) = (x & !y).overflowing_add(u64::from(carry));
        i += 1;
    }
    if i < m {
        for j in i..m {
            out[j] = a[j] & !b[j];
        }
        i = m;
    }
    while i < n && (borrow_a || carry) {
        let (x, ba) = a[i].overflowing_sub(u64::from(borrow_a));
        borrow_a = ba;
        (out[i], carry) = x.overflowing_add(u64::from(carry));
        i += 1;
    }
    debug_assert!(!carry);
    if i < n {
        copy_words(&mut out[i..n], &a[i..n]);
    }
    n
}

/// `a & (b - 1)` for normalized `a >= 0, b >= 1`, into `out[..min(a.len(), b.len())]`.
#[inline]
pub(crate) fn bitwise_andn_pos_neg(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let m = a.len().min(b.len());
    let mut borrow = true;
    let mut i = 0;
    while i < m && borrow {
        let (y, bb) = b[i].overflowing_sub(1);
        borrow = bb;
        out[i] = a[i] & y;
        i += 1;
    }
    for j in i..m {
        out[j] = a[j] & b[j];
    }
    m
}

/// `(((a - 1) | b) + 1)` for normalized `a >= 1, b >= 0`, into `out[..max(a.len(), b.len()) + 1]`.
#[cold]
pub(crate) fn bitwise_andn_neg_pos(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let m = a.len().min(b.len());
    let n = a.len().max(b.len());
    let (mut borrow_a, mut carry) = (true, true);
    let mut i = 0;
    while i < m && (borrow_a || carry) {
        let (x, ba) = a[i].overflowing_sub(u64::from(borrow_a));
        borrow_a = ba;
        (out[i], carry) = (x | b[i]).overflowing_add(u64::from(carry));
        i += 1;
    }
    if i < m {
        for j in i..m {
            out[j] = a[j] | b[j];
        }
        i = m;
    }
    if a.len() > m {
        while i < n && (borrow_a || carry) {
            let (x, ba) = a[i].overflowing_sub(u64::from(borrow_a));
            borrow_a = ba;
            (out[i], carry) = x.overflowing_add(u64::from(carry));
            i += 1;
        }
        if i < n {
            copy_words(&mut out[i..n], &a[i..n]);
            return n;
        }
    } else if b.len() > m {
        debug_assert!(!borrow_a);
        while i < n && carry {
            (out[i], carry) = b[i].overflowing_add(1);
            i += 1;
        }
        if i < n {
            copy_words(&mut out[i..n], &b[i..n]);
            return n;
        }
    }
    if carry {
        out[n] = 1;
        n + 1
    } else {
        n
    }
}

/// `(b - 1) & !(a - 1)` for normalized `a >= 1, b >= 1`, into `out[..b.len()]`.
#[cold]
pub(crate) fn bitwise_andn_neg_neg(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let n = b.len();
    let m = a.len().min(n);
    let (mut borrow_a, mut borrow_b) = (true, true);
    let mut i = 0;
    while i < m && (borrow_a || borrow_b) {
        let (x, ba) = a[i].overflowing_sub(u64::from(borrow_a));
        let (y, bb) = b[i].overflowing_sub(u64::from(borrow_b));
        borrow_a = ba;
        borrow_b = bb;
        out[i] = y & !x;
        i += 1;
    }
    if i < m {
        for j in i..m {
            out[j] = b[j] & !a[j];
        }
        i = m;
    }
    while i < n && borrow_b {
        let (y, bb) = b[i].overflowing_sub(1);
        borrow_b = bb;
        out[i] = y;
        i += 1;
    }
    if i < n {
        copy_words(&mut out[i..n], &b[i..n]);
    }
    n
}

/// `(a << count) - word` for normalized nonzero `a`, `count >= 1`, `1 <= word < 2^count`,
/// into `out` (same capacity as `shift_left(a, count)`). Returns limbs written.
#[inline]
pub(crate) fn shift_left_sub_word(a: &[u64], count: usize, word: u64, out: &mut [u64]) -> usize {
    let len = shift_left(a, count, out);
    let mut borrow;
    (out[0], borrow) = out[0].overflowing_sub(word);
    let mut i = 1;
    while borrow {
        (out[i], borrow) = out[i].overflowing_sub(1);
        i += 1;
    }
    len
}

/// `(a << count) | b` for normalized non-empty non-negative magnitudes `a` and `b`,
/// `count >= 1`, into `out` of exact length `max(shifted_len(a, count), b.len())`.
/// Uses dependency-free `(a[i] << bits) | (a[i - 1] >> inv)` loops so LLVM vectorizes with SIMD.
#[inline(always)]
pub(crate) fn shift_left_or_pos(a: &[u64], count: usize, b: &[u64], out: &mut [u64]) {
    let (words, bits) = (count / 64, (count % 64) as u32);
    let na = a.len();
    let nb = b.len();
    if words == 0 {
        let inv = 64 - bits;
        let m = na.min(nb);
        out[0] = (a[0] << bits) | b[0];
        if m > 1 {
            let dst = &mut out[1..m];
            let cur = &a[1..m];
            let prev = &a[..m - 1];
            let bv = &b[1..m];
            for i in 0..m - 1 {
                dst[i] = (cur[i] << bits) | (prev[i] >> inv) | bv[i];
            }
        }
        if na > m {
            let dst = &mut out[m..na];
            let cur = &a[m..na];
            let prev = &a[m - 1..na - 1];
            for i in 0..na - m {
                dst[i] = (cur[i] << bits) | (prev[i] >> inv);
            }
            let top = a[na - 1] >> inv;
            if top != 0 {
                out[na] = top;
            }
        } else {
            let top = a[na - 1] >> inv;
            if top != 0 {
                if na < nb {
                    out[na] = top | b[na];
                    if na + 1 < nb {
                        copy_words(&mut out[na + 1..nb], &b[na + 1..nb]);
                    }
                } else {
                    out[na] = top;
                }
            } else if na < nb {
                copy_words(&mut out[na..nb], &b[na..nb]);
            }
        }
        return;
    }
    let low_b = words.min(nb);
    if low_b > 0 {
        copy_words(&mut out[..low_b], &b[..low_b]);
    }
    if words > low_b {
        out[low_b..words].fill(0);
    }
    let mut carry = 0_u64;
    if bits == 0 {
        for i in 0..na {
            let idx = words + i;
            let bv = if idx < nb { b[idx] } else { 0 };
            out[idx] = a[i] | bv;
        }
    } else {
        let inv = 64 - bits;
        for i in 0..na {
            let limb = a[i];
            let idx = words + i;
            let bv = if idx < nb { b[idx] } else { 0 };
            out[idx] = ((limb << bits) | carry) | bv;
            carry = limb >> inv;
        }
    }
    let mut end = words + na;
    if carry != 0 {
        let bv = if end < nb { b[end] } else { 0 };
        out[end] = carry | bv;
        end += 1;
    }
    if end < nb {
        copy_words(&mut out[end..nb], &b[end..nb]);
    }
}

/// Shifts `dst[..n]` left in place by `bits` (`1..=63`), writing `dst[n]` if the top limb carries.
/// Returns the new limb count (`n` or `n + 1`).
#[inline(always)]
pub(crate) fn shift_left_bits_inplace(dst: &mut [u64], n: usize, bits: u32) -> usize {
    debug_assert!((1..64).contains(&bits) && n >= 1);
    let inv = 64 - bits;
    let top = dst[n - 1] >> inv;
    if top != 0 {
        dst[n] = top;
    }
    let mut i = n;
    while i >= 5 {
        let w4 = dst[i - 1];
        let w3 = dst[i - 2];
        let w2 = dst[i - 3];
        let w1 = dst[i - 4];
        let w0 = dst[i - 5];
        dst[i - 1] = (w4 << bits) | (w3 >> inv);
        dst[i - 2] = (w3 << bits) | (w2 >> inv);
        dst[i - 3] = (w2 << bits) | (w1 >> inv);
        dst[i - 4] = (w1 << bits) | (w0 >> inv);
        i -= 4;
    }
    while i >= 2 {
        dst[i - 1] = (dst[i - 1] << bits) | (dst[i - 2] >> inv);
        i -= 1;
    }
    dst[0] <<= bits;
    n + usize::from(top != 0)
}

/// Computes `(dst[..na] << bits) | b` in place into `dst[..out_len]` for `1 <= bits < 64`,
/// where `out_len = (na + top_carry).max(b.len()) <= dst.len()`.
#[inline(always)]
pub(crate) fn shift_left_bits_or_pos_inplace(
    dst: &mut [u64],
    na: usize,
    bits: u32,
    b: &[u64],
) -> usize {
    debug_assert!((1..64).contains(&bits) && na >= 1);
    let inv = 64 - bits;
    let nb = b.len();
    let top = dst[na - 1] >> inv;
    let shifted_len = na + usize::from(top != 0);
    let out_len = shifted_len.max(nb);
    if nb > shifted_len {
        copy_words(&mut dst[shifted_len..nb], &b[shifted_len..nb]);
    }
    if top != 0 {
        dst[na] = if na < nb { top | b[na] } else { top };
    }
    let mut i = na;
    if nb >= na {
        while i >= 5 {
            let w4 = dst[i - 1];
            let w3 = dst[i - 2];
            let w2 = dst[i - 3];
            let w1 = dst[i - 4];
            let w0 = dst[i - 5];
            dst[i - 1] = (w4 << bits) | (w3 >> inv) | b[i - 1];
            dst[i - 2] = (w3 << bits) | (w2 >> inv) | b[i - 2];
            dst[i - 3] = (w2 << bits) | (w1 >> inv) | b[i - 3];
            dst[i - 4] = (w1 << bits) | (w0 >> inv) | b[i - 4];
            i -= 4;
        }
        while i >= 2 {
            dst[i - 1] = (dst[i - 1] << bits) | (dst[i - 2] >> inv) | b[i - 1];
            i -= 1;
        }
        dst[0] = (dst[0] << bits) | b[0];
    } else {
        while i > nb && i >= 2 {
            dst[i - 1] = (dst[i - 1] << bits) | (dst[i - 2] >> inv);
            i -= 1;
        }
        while i >= 5 {
            let w4 = dst[i - 1];
            let w3 = dst[i - 2];
            let w2 = dst[i - 3];
            let w1 = dst[i - 4];
            let w0 = dst[i - 5];
            dst[i - 1] = (w4 << bits) | (w3 >> inv) | b[i - 1];
            dst[i - 2] = (w3 << bits) | (w2 >> inv) | b[i - 2];
            dst[i - 3] = (w2 << bits) | (w1 >> inv) | b[i - 3];
            dst[i - 4] = (w1 << bits) | (w0 >> inv) | b[i - 4];
            i -= 4;
        }
        while i >= 2 {
            dst[i - 1] = (dst[i - 1] << bits) | (dst[i - 2] >> inv) | b[i - 1];
            i -= 1;
        }
        dst[0] = (dst[0] << bits) | b[0];
    }
    out_len
}

/// Writes `a·b` into all `a.len() + b.len()` limbs of `out` using the full dispatcher
/// (schoolbook, Karatsuba, Toom-3, three-prime NTT) with a reused thread-local workspace.
pub(crate) fn mul_large(a: &[u64], b: &[u64], out: &mut [u64]) {
    product::mul_with_scratch(a, b, out);
}

/// Writes `a²` into all `2·a.len()` limbs of `out` using the full dispatcher with a reused
/// thread-local workspace.
pub(crate) fn sqr_large(a: &[u64], out: &mut [u64]) {
    product::sqr_with_scratch(a, out);
}

/// `(⌊a/b⌋, a mod b)` for normalized `a` and nonzero normalized `b`.
pub(crate) fn divide_limbs(a: &[u64], b: &[u64]) -> (Vec<u64>, Vec<u64>) {
    division::divide(a, b)
}

/// Normalized magnitude quotient `⌊a/b⌋` (rounded up when `round_up` and inexact).
pub(crate) fn quotient_limbs(a: &[u64], b: &[u64], round_up: bool) -> Vec<u64> {
    division::quotient(a, b, round_up)
}

/// `a << count` into `out` (at least `a.len() + count / 64 + usize::from(top_carry)` limbs);
/// returns the exact limb count written.
#[inline(always)]
pub fn shift_left(a: &[u64], count: usize, out: &mut [u64]) -> usize {
    let (words, bits) = (count / 64, (count % 64) as u32);
    if words > 0 {
        out[..words].fill(0);
    }
    let n = a.len();
    if bits == 0 {
        copy_words(&mut out[words..words + n], a);
        return words + n;
    }
    let inv = 64 - bits;
    let dst = &mut out[words..words + n];
    dst[0] = a[0] << bits;
    if n > 1 {
        let d = &mut dst[1..n];
        let cur = &a[1..n];
        let prev = &a[..n - 1];
        for i in 0..n - 1 {
            d[i] = (cur[i] << bits) | (prev[i] >> inv);
        }
    }
    let carry = a[n - 1] >> inv;
    if carry != 0 {
        out[words + n] = carry;
        words + n + 1
    } else {
        words + n
    }
}

/// `a >> count` (`count` below `64 * a.len()`), rounded toward zero, into the
/// `a.len() - count / 64` limbs of `out`; returns that length and whether a set bit was
/// shifted out.
#[inline]
pub fn shift_right(a: &[u64], count: usize, out: &mut [u64]) -> (usize, bool) {
    let (words, bits) = (count / 64, (count % 64) as u32);
    let len = a.len() - words;
    let low_lost = a[..words].iter().any(|&limb| limb != 0);
    if bits == 0 {
        copy_words(&mut out[..len], &a[words..]);
        return (len, low_lost);
    }
    let lost = low_lost || (a[words] & ((1 << bits) - 1)) != 0;
    let inv = 64 - bits;
    let src = &a[words..];
    let dst = &mut out[..len];
    for i in 0..len - 1 {
        dst[i] = (src[i] >> bits) | (src[i + 1] << inv);
    }
    dst[len - 1] = src[len - 1] >> bits;
    (len, lost)
}

/// Writes `a * word` without reading the destination.
#[inline]
pub fn mul_word(a: &[u64], word: u64, dest: &mut [u64]) -> usize {
    let carry = if word.is_power_of_two() {
        let shift = word.trailing_zeros();
        let low = &mut dest[..a.len()];
        let mut carry = 0;
        for i in 0..a.len() {
            low[i] = (a[i] << shift) | carry;
            carry = a[i].unbounded_shr(64 - shift);
        }
        carry
    } else {
        let low = &mut dest[..a.len()];
        let mut carry = 0;
        for i in 0..a.len() {
            (low[i], carry) = a[i].carrying_mul(word, carry);
        }
        carry
    };
    dest[a.len()] = carry;
    a.len() + usize::from(carry != 0)
}

/// Multiplies magnitudes into caller-provided scratch; no prior contents are read.
pub fn mul(a: &[u64], b: &[u64], mut out: &mut [u64]) -> usize {
    if let (Some(x), Some(y)) = (a.as_array::<4>(), b.as_array::<4>()) {
        *out.first_chunk_mut::<8>().expect("eight product limbs") = mul4(x, y);
        return 8;
    }
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    if let &[word] = b {
        return mul_word(a, word, out);
    }
    let (blocks, tail) = b.as_chunks::<4>();
    if let Some((first, rest)) = blocks.split_first() {
        product_block::<4, false>(a, first, out);
        out = &mut out[4..];
        for block in rest {
            product_block::<4, true>(a, block, out);
            out = &mut out[4..];
        }
        product_tail::<true>(a, tail, out);
    } else if b.is_empty() {
        out[..a.len()].fill(0);
    } else {
        product_tail::<false>(a, tail, out);
    }
    a.len() + b.len()
}

/// Sum of two four-limb magnitudes in five limbs.
#[inline(always)]
pub fn add4(a: &[u64; 4], b: &[u64; 4]) -> [u64; 5] {
    let (s0, carry) = a[0].overflowing_add(b[0]);
    let (s1, carry) = a[1].carrying_add(b[1], carry);
    let (s2, carry) = a[2].carrying_add(b[2], carry);
    let (s3, carry) = a[3].carrying_add(b[3], carry);
    [s0, s1, s2, s3, u64::from(carry)]
}

/// `a - b` modulo 2^256 for four-limb magnitudes, and whether it borrowed (`a < b`).
#[inline(always)]
pub fn sub4(a: &[u64; 4], b: &[u64; 4]) -> ([u64; 4], bool) {
    let (d0, borrow) = a[0].overflowing_sub(b[0]);
    let (d1, borrow) = a[1].borrowing_sub(b[1], borrow);
    let (d2, borrow) = a[2].borrowing_sub(b[2], borrow);
    let (d3, borrow) = a[3].borrowing_sub(b[3], borrow);
    ([d0, d1, d2, d3], borrow)
}

/// Fixed operands for both the boxed product and the scratch product in modular arithmetic.
#[inline(always)]
pub fn mul4(a: &[u64; 4], b: &[u64; 4]) -> [u64; 8] {
    let [p0, r1, r2, r3, r4] = mul4_word(a, b[0]);
    let [p1, r2, r3, r4, r5] = add_row(mul4_word(a, b[1]), [r1, r2, r3, r4]);
    let [p2, r3, r4, r5, r6] = add_row(mul4_word(a, b[2]), [r2, r3, r4, r5]);
    let [p3, p4, p5, p6, p7] = add_row(mul4_word(a, b[3]), [r3, r4, r5, r6]);
    [p0, p1, p2, p3, p4, p5, p6, p7]
}

/// A scalar row: add the four high product halves to the adjacent low halves as a
/// single carry chain, independent of the carry chain that adds the previous row.
#[inline(always)]
fn mul4_word(a: &[u64; 4], word: u64) -> [u64; 5] {
    let (p0, h0) = a[0].carrying_mul(word, 0);
    let (l1, h1) = a[1].carrying_mul(word, 0);
    let (l2, h2) = a[2].carrying_mul(word, 0);
    let (l3, h3) = a[3].carrying_mul(word, 0);
    let (p1, carry) = h0.overflowing_add(l1);
    let (p2, carry) = h1.carrying_add(l2, carry);
    let (p3, carry) = h2.carrying_add(l3, carry);
    [p0, p1, p2, p3, h3 + u64::from(carry)]
}

#[inline(always)]
fn add_row(row: [u64; 5], previous: [u64; 4]) -> [u64; 5] {
    let (p0, carry) = row[0].overflowing_add(previous[0]);
    let (p1, carry) = row[1].carrying_add(previous[1], carry);
    let (p2, carry) = row[2].carrying_add(previous[2], carry);
    let (p3, carry) = row[3].carrying_add(previous[3], carry);
    // Even the maximal scalar row plus four all-ones overlap limbs fits in five.
    [p0, p1, p2, p3, row[4] + u64::from(carry)]
}

/// The six distinct cross products occupy columns 1..=6. Only 0*3 and 1*2
/// start in the same column. Add those as a double word, carrying into 2*3
/// two columns higher; the remaining halves form just one carry chain.
#[inline(always)]
pub fn square4(&[a, b, c, d]: &[u64; 4]) -> [u64; 8] {
    let (x1, h1) = a.carrying_mul(b, 0);
    let (l2, h2) = a.carrying_mul(c, 0);
    let (middle, carry) = (u128::from(a) * u128::from(d)).overflowing_add(u128::from(b) * u128::from(c));
    let (l4, h4) = b.carrying_mul(d, 0);
    let (l5, h5) = c.carrying_mul(d, u64::from(carry));
    let (x2, carry) = h1.overflowing_add(l2);
    let (x3, carry) = h2.carrying_add(middle as u64, carry);
    let (x4, carry) = l4.carrying_add((middle >> 64) as u64, carry);
    let (x5, carry) = h4.carrying_add(l5, carry);
    let x6 = h5 + u64::from(carry);

    // Double this cross term with adjacent shifts, so adding it to the four
    // disjoint diagonal squares needs only a single one-bit carry chain.
    let (p0, h0) = a.carrying_mul(a, 0);
    let (l2, h2) = b.carrying_mul(b, 0);
    let (l4, h4) = c.carrying_mul(c, 0);
    let (l6, h6) = d.carrying_mul(d, 0);
    let (p1, carry) = h0.overflowing_add(x1 << 1);
    let (p2, carry) = l2.carrying_add(x2 << 1 | x1 >> 63, carry);
    let (p3, carry) = h2.carrying_add(x3 << 1 | x2 >> 63, carry);
    let (p4, carry) = l4.carrying_add(x4 << 1 | x3 >> 63, carry);
    let (p5, carry) = h4.carrying_add(x5 << 1 | x4 >> 63, carry);
    let (p6, carry) = l6.carrying_add(x6 << 1 | x5 >> 63, carry);
    let p7 = h6 + (x6 >> 63) + u64::from(carry);
    [p0, p1, p2, p3, p4, p5, p6, p7]
}

#[inline]
fn product_tail<const ADD: bool>(a: &[u64], tail: &[u64], out: &mut [u64]) {
    match tail {
        [] => {}
        &[x] => product_block::<1, ADD>(a, &[x], out),
        &[x, y] => product_block::<2, ADD>(a, &[x, y], out),
        &[x, y, z] => product_block::<3, ADD>(a, &[x, y, z], out),
        _ => unreachable!("tail of four-limb chunks"),
    }
}

/// Write `a * block`, adding the previous blocks' overlap in `out[..a.len()]` if `ADD`. The next
/// `N` limbs have no previous contribution. Keep the unfinished columns in a fixed-size
/// window: each input limb finalizes one output limb, not one store per partial product.
#[inline]
fn product_block<const N: usize, const ADD: bool>(a: &[u64], block: &[u64; N], out: &mut [u64]) {
    let (digits, top) = out.split_at_mut(a.len());
    let mut window = [0; N];
    for (index, &word) in a.iter().enumerate() {
        let digit = &mut digits[index];
        let mut carry;
        (*digit, carry) = word.carrying_mul_add(block[0], window[0], if ADD { *digit } else { 0 });
        for i in 1..N {
            (window[i - 1], carry) = word.carrying_mul_add(block[i], window[i], carry);
        }
        window[N - 1] = carry;
    }
    top[..N].copy_from_slice(&window);
}

/// Computes a square without reading prior contents.
#[inline]
pub fn square(a: &[u64], out: &mut [u64]) -> usize {
    if let Some(four) = a.as_array::<4>() {
        *out.first_chunk_mut::<8>().expect("eight square limbs") = square4(four);
        return 8;
    }
    variable_square(a, out)
}

/// Each off-diagonal product is computed once; combine twice their sum with the
/// diagonal squares in a single carry pass.
#[inline(always)]
pub(super) fn variable_square(a: &[u64], out: &mut [u64]) -> usize {
    let n = a.len();
    let Some((&first, rest)) = a.split_first() else { return 0 };
    out[0] = 0;
    let mut carry = 0;
    let row = &mut out[1..n];
    for j in 0..n - 1 {
        (row[j], carry) = first.carrying_mul(rest[j], carry);
    }
    out[n] = carry;
    for i in 1..n {
        let x = a[i];
        let (row, ys) = (&mut out[2 * i + 1..i + n], &a[i + 1..]);
        let mut carry = 0;
        for j in 0..ys.len() {
            (row[j], carry) = x.carrying_mul_add(ys[j], row[j], carry);
        }
        out[i + n] = carry;
    }
    let mut carry = 0;
    let pairs = &mut out[..2 * n].as_chunks_mut::<2>().0[..n];
    for (index, pair) in pairs.iter_mut().enumerate() {
        let word = a[index];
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

/// The transform length for operands of `a` and `b` limbs, `None` beyond the prime's
/// `2^32` roots of unity. The caller ([`super::product`]) chooses when to transform.
fn ntt_size(a: usize, b: usize) -> Option<usize> {
    // Four base-2^16 digits per limb, with enough padding for linear convolution.
    // Each coefficient is at most (n/2) * (2^16 - 1)^2 < 2^63 < p, so
    // one residue recovers the exact coefficient even at the maximum transform size.
    let n = a.checked_add(b)?.checked_mul(4)?.checked_next_power_of_two()?;
    (n as u64 <= 1 << 32 && n <= isize::MAX as usize / size_of::<u64>()).then_some(n)
}

#[inline]
const fn ntt_add(a: u64, b: u64) -> u64 {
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
const fn ntt_sub(a: u64, b: u64) -> u64 {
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

const fn ntt_scale(n: usize) -> u64 {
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

/// Writes `a·b` (or `a²` for `b = None`) with the Goldilocks transform into the first
/// `a.len() + b.len()` limbs of `out`, returning that length; `None` when too long.
pub(super) fn ntt_into(a: &[u64], b: Option<&[u64]>, out: &mut [u64]) -> Option<usize> {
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


/// Largest per-buffer capacity retained in the thread-local wide limb scratch pool (512 KiB).
const MAX_WIDE_BUF_CAP: usize = 1 << 16;

struct WideBufs {
    a: Vec<u64>,
    b: Vec<u64>,
    out: Vec<u64>,
}

impl WideBufs {
    const fn new() -> Self {
        Self { a: Vec::new(), b: Vec::new(), out: Vec::new() }
    }
}

std::thread_local! {
    static WIDE_BUFS: std::cell::Cell<WideBufs> = const { std::cell::Cell::new(WideBufs::new()) };
}

fn with_wide_bufs<T>(f: impl FnOnce(&mut WideBufs) -> T) -> T {
    let mut bufs = WIDE_BUFS.with(|slot| slot.replace(WideBufs::new()));
    let result = f(&mut bufs);
    if bufs.a.capacity() > MAX_WIDE_BUF_CAP {
        bufs.a = Vec::new();
    }
    if bufs.b.capacity() > MAX_WIDE_BUF_CAP {
        bufs.b = Vec::new();
    }
    if bufs.out.capacity() > MAX_WIDE_BUF_CAP {
        bufs.out = Vec::new();
    }
    WIDE_BUFS.with(|slot| slot.set(bufs));
    result
}

/// Dedicated 64-bit-limb squaring above the inline storage range.
pub fn wide_square(n: &BigUint) -> BigUint {
    with_wide_bufs(|bufs| {
        bufs.a.clear();
        bufs.a.extend(n.iter_u64_digits());
        if bufs.a.is_empty() {
            return BigUint::ZERO;
        }
        let out_len = 2 * bufs.a.len();
        if bufs.out.len() < out_len {
            bufs.out.resize(out_len, 0);
        }
        product::sqr_with_scratch(&bufs.a, &mut bufs.out[..out_len]);
        big_from_limbs(&bufs.out[..out_len])
    })
}

/// `a·b` of two limb slices as a `BigUint`, reusing thread-local output storage.
pub(crate) fn mul_limbs_big(a: &[u64], b: &[u64]) -> BigUint {
    if a.is_empty() || b.is_empty() {
        return BigUint::ZERO;
    }
    with_wide_bufs(|bufs| {
        let out_len = a.len() + b.len();
        if bufs.out.len() < out_len {
            bufs.out.resize(out_len, 0);
        }
        product::mul_with_scratch(a, b, &mut bufs.out[..out_len]);
        big_from_limbs(&bufs.out[..out_len])
    })
}

/// `a²` of a limb slice as a `BigUint`, reusing thread-local output storage.
pub(crate) fn sqr_limbs_big(a: &[u64]) -> BigUint {
    if a.is_empty() {
        return BigUint::ZERO;
    }
    with_wide_bufs(|bufs| {
        let out_len = 2 * a.len();
        if bufs.out.len() < out_len {
            bufs.out.resize(out_len, 0);
        }
        product::sqr_with_scratch(a, &mut bufs.out[..out_len]);
        big_from_limbs(&bufs.out[..out_len])
    })
}

/// `a·b` for a borrowed inline magnitude `a` and a wide `BigUint` `b`, avoiding temporary
/// `BigInt` materialization of `a`.
pub(crate) fn multiply_mixed(a: &[u64], b: &BigUint) -> BigUint {
    if a.is_empty() {
        return BigUint::ZERO;
    }
    with_wide_bufs(|bufs| {
        bufs.b.clear();
        bufs.b.extend(b.iter_u64_digits());
        if bufs.b.is_empty() {
            return BigUint::ZERO;
        }
        let out_len = a.len() + bufs.b.len();
        if bufs.out.len() < out_len {
            bufs.out.resize(out_len, 0);
        }
        product::mul_with_scratch(a, &bufs.b, &mut bufs.out[..out_len]);
        big_from_limbs(&bufs.out[..out_len])
    })
}

/// A `num-bigint` magnitude from little-endian limbs, high zero limbs allowed.
pub(super) fn big_from_limbs(words: &[u64]) -> BigUint {
    #[cfg(target_endian = "little")]
    {
        // SAFETY: on little-endian targets each initialized u64 consists of its low then
        // high u32. u64 alignment is sufficient; the resulting slice only borrows `words`.
        BigUint::from_slice(unsafe {
            core::slice::from_raw_parts(words.as_ptr().cast::<u32>(), 2 * words.len())
        })
    }
    #[cfg(target_endian = "big")]
    {
        BigUint::new(words.iter().flat_map(|&x| [x as u32, (x >> 32) as u32]).collect())
    }
}

/// `a·b` through x2's 64-bit multiplication kernels (schoolbook, Karatsuba, Toom-3,
/// three-prime NTT) with reused thread-local limb buffers.
pub fn multiply(a: &BigUint, b: &BigUint) -> BigUint {
    let a_len = a.iter_u64_digits().len();
    let b_len = b.iter_u64_digits().len();
    if a_len == 0 || b_len == 0 {
        return BigUint::ZERO;
    }
    with_wide_bufs(|bufs| {
        bufs.a.clear();
        bufs.a.extend(a.iter_u64_digits());
        bufs.b.clear();
        bufs.b.extend(b.iter_u64_digits());
        let out_len = bufs.a.len() + bufs.b.len();
        if bufs.out.len() < out_len {
            bufs.out.resize(out_len, 0);
        }
        product::mul_with_scratch(&bufs.a, &bufs.b, &mut bufs.out[..out_len]);
        big_from_limbs(&bufs.out[..out_len])
    })
}

/// `(⌊a/b⌋, a mod b)` for nonzero `b`. From the Burnikel–Ziegler divisor size this runs x2's
/// division over its own multiplication: schoolbook for short quotients, a corrected estimate
/// from leading limbs for quotients much shorter than the divisor, else Burnikel–Ziegler.
pub fn div_rem(a: &BigUint, b: &BigUint) -> (BigUint, BigUint) {
    if b.iter_u64_digits().len() < division::BURNIKEL_ZIEGLER || a < b {
        return num_integer::Integer::div_rem(a, b);
    }
    with_wide_bufs(|bufs| {
        bufs.a.clear();
        bufs.a.extend(a.iter_u64_digits());
        bufs.b.clear();
        bufs.b.extend(b.iter_u64_digits());
        let (q, r) = division::divide(&bufs.a, &bufs.b);
        (big_from_limbs(&q), big_from_limbs(&r))
    })
}

/// Magnitude quotient alone; round up when signed floor division needs a more negative
/// result. The wide kernel handles that adjustment before converting out of its workspace.
pub fn wide_quotient(a: &BigUint, b: &BigUint, round_up: bool) -> BigUint {
    if b.iter_u64_digits().len() < division::BURNIKEL_ZIEGLER || a < b {
        return if round_up { num_integer::Integer::div_ceil(a, b) } else { a / b };
    }
    with_wide_bufs(|bufs| {
        bufs.a.clear();
        bufs.a.extend(a.iter_u64_digits());
        bufs.b.clear();
        bufs.b.extend(b.iter_u64_digits());
        big_from_limbs(&division::quotient(&bufs.a, &bufs.b, round_up))
    })
}

/// `base^exponent` for a nonzero base, squaring from the high exponent bit.
pub fn power(base: &BigUint, exponent: u64) -> BigUint {
    let Some(top) = exponent.checked_ilog2() else {
        return BigUint::ONE;
    };
    let base = base.to_u64_digits();
    let mut result = base.clone();
    for bit in (0..top).rev() {
        result = product::square(&result);
        product::trim(&mut result);
        if (exponent >> bit) & 1 != 0 {
            result = product::multiply(&result, &base);
            product::trim(&mut result);
        }
    }
    big_from_limbs(&result)
}

/// `word^exponent` for `word ≥ 2`, squaring from the high exponent bit so every other
/// multiplication is by the word itself.
pub fn word_power(word: u64, exponent: u64) -> BigUint {
    let Some(top) = exponent.checked_ilog2() else {
        return BigUint::ONE;
    };
    let mut result = vec![word];
    for bit in (0..top).rev() {
        result = product::square(&result);
        product::trim(&mut result);
        if (exponent >> bit) & 1 != 0 {
            let mut carry = 0_u128;
            for limb in &mut result {
                let wide = u128::from(*limb) * u128::from(word) + carry;
                *limb = wide as u64;
                carry = wide >> 64;
            }
            if carry != 0 {
                result.push(carry as u64);
            }
        }
    }
    big_from_limbs(&result)
}

/// Decimal text of `±words` (normalized and nonzero): divide and conquer over
/// powers of `10^19`, where num-bigint splits with its slower division.
pub fn decimal_text(negative: bool, words: &[u64]) -> String {
    let digits = decimal::to_decimal(words);
    let mut text = String::with_capacity(digits.len() + 1);
    if negative {
        text.push('-');
    }
    text.push_str(core::str::from_utf8(&digits).expect("decimal digits"));
    text
}

/// `Integer::parse_bytes`, except that long decimal digit strings (with an optional sign)
/// convert by divide and conquer instead of num-bigint's quadratic loop.
pub fn parse_integer(text: &[u8], radix: u32) -> Option<Integer> {
    if radix == 10 && text.len() >= decimal::PARSE_MIN_DIGITS {
        let (sign, digits) = match text {
            [b'-', digits @ ..] => (Sign::Minus, digits),
            [b'+', digits @ ..] => (Sign::Plus, digits),
            digits => (Sign::Plus, digits),
        };
        if !digits.is_empty() && digits.iter().all(u8::is_ascii_digit) {
            return Some(Integer::from_biguint(sign, big_from_limbs(&decimal::parse_decimal(digits))));
        }
    }
    Integer::parse_bytes(text, radix)
}

/// For `a >= b > 0` of the same width, the leading limbs can prove `a < 2*b`.
#[inline]
const fn quotient_is_one(a: &[u64], b: &[u64]) -> bool {
    a.len() == b.len() && {
        let top = b.len() - 1;
        a[top] - b[top] < b[top]
    }
}

/// The single-word complement `c` of a four-word divisor `2^256 - c`.
#[inline]
pub const fn radix_complement4(b: &[u64]) -> Option<u64> {
    match b {
        &[lo, u64::MAX, u64::MAX, u64::MAX] if lo != 0 => Some(lo.wrapping_neg()),
        _ => None,
    }
}

/// Finish a reduction modulo `2^256 - c`: the remaining high word has weight `c`.
#[inline]
fn fold4(r: &[u64; 4], carry: u64, c: u64) -> [u64; 4] {
    let extra = u128::from(carry) * u128::from(c);
    let (lo, c0) = r[0].overflowing_add(extra as u64);
    let (hi, c1) = r[1].carrying_add((extra >> 64) as u64, c0);
    let (mid, c2) = r[2].overflowing_add(u64::from(c1));
    let (top, wrap) = r[3].overflowing_add(u64::from(c2));
    if wrap {
        cold_path();
        // The wrapped value is strictly below c * 2^64, so +c fits in two words.
        let value = (u128::from(hi) << 64 | u128::from(lo)) + u128::from(c);
        [value as u64, (value >> 64) as u64, 0, 0]
    } else if lo >= c.wrapping_neg() && hi & mid & top == u64::MAX {
        cold_path();
        [lo.wrapping_add(c), 0, 0, 0]
    } else {
        [lo, hi, mid, top]
    }
}

#[inline]
fn fold_high4<const N: usize>(mut low: [u64; 4], high: &[u64; N], c: u64) -> [u64; 4] {
    let mut carry = 0;
    for i in 0..N {
        (low[i], carry) = high[i].carrying_mul_add(c, low[i], carry);
    }
    for digit in &mut low[N..] {
        let overflow;
        (*digit, overflow) = digit.overflowing_add(carry);
        carry = u64::from(overflow);
    }
    fold4(&low, carry, c)
}

/// Reduce a dividend of more than four words by `2^256 - c`; `None` for four or fewer.
#[inline]
pub fn remainder_mod4(a: &[u64], c: u64) -> Option<[u64; 4]> {
    let (low, high) = a.split_first_chunk::<4>()?;
    Some(match *high {
        [] => return None,
        [x] => fold4(low, x, c),
        [x, y] => fold_high4(*low, &[x, y], c),
        [x, y, z] => fold_high4(*low, &[x, y, z], c),
        [x, y, z, w] => fold_high4(*low, &[x, y, z, w], c),
        // Above 2^512 the residue of the upper words is the four-word high part.
        _ => fold_high4(*low, &remainder_mod4(high, c)?, c),
    })
}

/// Keep both the four-word product window and its reduction fixed width, even
/// when the normalized product has only seven words.
#[inline]
pub fn product_mod4(a: &[u64; 4], b: &[u64; 4], c: u64) -> [u64; 4] {
    let product = if core::ptr::eq(a, b) { square4(a) } else { mul4(a, b) };
    let [low, high] = product.as_chunks::<4>().0 else { unreachable!() };
    fold_high4(*low, high, c)
}

/// Unsigned remainder of two inline magnitudes (`a > b > 0`) into divisor-width storage.
pub fn remainder(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    if let &[word] = b {
        out[0] = divide_by_word(a, word, None);
        return 1;
    }
    if quotient_is_one(a, b) {
        return sub(a, b, out);
    }
    if let Some(c) = radix_complement4(b)
        && let Some(words) = remainder_mod4(a, c)
    {
        out[..4].copy_from_slice(&words);
        return 4;
    }
    if let Some(len) = reduce_near_radix(|| a.iter().copied(), b.iter().copied(), out) {
        return len;
    }
    long_remainder(a, b, out)
}

/// [`remainder`] by Knuth's algorithm D, kept out of line so the fixed-modulus fast paths
/// above do not carry its workspace.
#[inline(never)]
fn long_remainder(a: &[u64], b: &[u64], out: &mut [u64]) -> usize {
    let n = b.len();
    let mut u = [0; MEDIUM_LIMBS + 1];
    let shift = long_division(a, b, &mut u, |_, _| {});
    let out = &mut out[..n];
    for i in 0..n {
        out[i] = (u[i] >> shift) | u[i + 1].unbounded_shl(64 - shift);
    }
    n
}

/// `a mod word` for a nonzero word, also writing `⌊a / word⌋` into `quotient[..a.len()]` when
/// given: one Möller–Granlund step per limb with the normalized divisor's reciprocal.
#[inline(never)]
fn divide_by_word(a: &[u64], word: u64, mut quotient: Option<&mut [u64]>) -> u64 {
    let shift = word.leading_zeros();
    let d = word << shift;
    let v = division::reciprocal(d);
    // The dividend shifted by `shift`: its extra top limb is below `d`, the first remainder.
    let mut rest = a.last().map_or(0, |&top| top.unbounded_shr(64 - shift));
    for i in (0..a.len()).rev() {
        let below = if i == 0 { 0 } else { a[i - 1].unbounded_shr(64 - shift) };
        let q;
        (q, rest) = division::div_2by1(rest, (a[i] << shift) | below, d, v);
        if let Some(out) = quotient.as_deref_mut() {
            out[i] = q;
        }
    }
    rest >> shift
}

/// Unsigned quotient of inline magnitudes, `a` no smaller than the nonzero `b`, into the low
/// `a.len() - b.len() + 1` limbs of zeroed `out`. Returns whether a remainder is left.
pub fn quotient(a: &[u64], b: &[u64], out: &mut [u64]) -> bool {
    if let &[word] = b {
        if word.is_power_of_two() {
            let shift = word.trailing_zeros();
            for i in 0..a.len().min(out.len()) {
                out[i] = (a[i] >> shift) | a.get(i + 1).copied().unwrap_or(0).unbounded_shl(64 - shift);
            }
            return a[0] & (word - 1) != 0;
        }
        return divide_by_word(a, word, Some(out)) != 0;
    }
    if quotient_is_one(a, b) {
        out[0] = 1;
        return a != b;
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
        let out = &mut out[..source.len()];
        let mut carry = 0;
        for i in 0..source.len() {
            out[i] = (source[i] << shift) | carry;
            carry = source[i].unbounded_shr(64 - shift);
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
    let reciprocal = division::reciprocal(v[n - 1]);
    for j in (0..=a.len() - n).rev() {
        let window = &mut u[j..=j + n];
        let high = u128::from(window[n]);
        let low = u128::from(window[n - 1]);
        let (mut q, mut r) = if high >= top {
            (u128::from(u64::MAX), low + top)
        } else {
            let (q, r) = division::div_2by1(high as u64, low as u64, v[n - 1], reciprocal);
            (u128::from(q), u128::from(r))
        };
        while r <= u128::from(u64::MAX) && q * next > (r << 64 | u128::from(window[n - 2])) {
            q -= 1;
            r += top;
        }
        let mut carry = 0;
        for i in 0..n {
            let product = q * u128::from(v[i]) + carry;
            let borrow;
            (window[i], borrow) = window[i].overflowing_sub(product as u64);
            carry = (product >> 64) + u128::from(borrow);
        }
        // The estimate was one too high when the subtraction borrowed past the window.
        let overshot = u128::from(window[n]) < carry;
        if overshot {
            let mut carry = false;
            for i in 0..n {
                (window[i], carry) = window[i].carrying_add(v[i], carry);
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
    // First fold directly from the two highest input blocks, including a partial
    // top block. Copying the top block into the accumulator before multiplying it
    // would add a full pass for the usual two-block dividend (a field product).
    let start = (len - 1) / k * k - k;
    let mut high = a().skip(start + k);
    let mut carry = 0;
    for (word, low) in words.iter_mut().zip(a().skip(start)) {
        (*word, carry) = high.next().unwrap_or(0).carrying_mul_add(c, low, carry);
    }
    fold_carry(words, c, carry);
    if start != 0 {
        // At most three blocks were admitted, so only the low block remains.
        carry = 0;
        for (word, low) in words.iter_mut().zip(a()) {
            (*word, carry) = word.carrying_mul_add(c, low, carry);
        }
        fold_carry(words, c, carry);
    }
    // The accumulator is below the radix. If >= m, subtracting m is just adding c
    // to the low word and discarding the carry through all higher all-ones words.
    if words[0] >= low && words[1..].iter().all(|&word| word == u64::MAX) {
        words[0] -= low;
        return Some(1);
    }
    Some(k)
}

/// Replaces `carry * radix` with `carry * c` in a radix of at least two limbs.
#[inline]
fn fold_carry(words: &mut [u64], c: u64, mut carry: u64) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radix_fold_handles_partial_blocks_and_carry() {
        for k in [2_usize, 4, 8] {
            for c in [1_u64, (1 << 32) + 977, u64::MAX] {
                let mut modulus = vec![u64::MAX; k];
                modulus[0] = c.wrapping_neg();
                let m = big_from_limbs(&modulus);
                for len in k + 1..=3 * k {
                    let mut a = vec![u64::MAX; len];
                    a[0] -= 1;
                    let mut out = vec![0; k];
                    let n = reduce_near_radix(|| a.iter().copied(), modulus.iter().copied(), &mut out).unwrap();
                    assert_eq!(big_from_limbs(&out[..n]), big_from_limbs(&a) % &m);
                    if k == 4 {
                        // Exercise each fixed-width fold, including a wrap and re-fold.
                        for top in [1, 1 << 63, u64::MAX] {
                            a[len - 1] = top;
                            let n = remainder(&a, &modulus, &mut out);
                            assert_eq!(big_from_limbs(&out[..n]), big_from_limbs(&a) % &m);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fixed_products_match_biguint_across_carry_boundaries() {
        // Vary every column of the square independently, particularly the carry
        // from a*d + b*c. Include unnormalized words as used in product scratch.
        let edges = [0, 1, 1 << 63, u64::MAX];
        for mut pattern in 0..256 {
            let a: [u64; 4] = core::array::from_fn(|_| {
                let word = edges[pattern % 4];
                pattern /= 4;
                word
            });
            let x = big_from_limbs(&a);
            assert_eq!(big_from_limbs(&square4(&a)), &x * &x, "square {a:x?}");
            for b in [[u64::MAX; 4], [!a[3], a[0], !a[1], a[2]]] {
                assert_eq!(big_from_limbs(&mul4(&a, &b)), &x * big_from_limbs(&b), "{a:x?} * {b:x?}");
            }
        }
    }

    #[test]
    fn fixed_field_products_reduce_before_normalization() {
        let max = u64::MAX;
        for c in [1_u64, 1 << 40, max] {
            let m = [c.wrapping_neg(), max, max, max];
            let values = [[0, 0, 0, 1], [max; 4], m, [m[0] - 1, max, max, max]];
            for a in &values {
                for b in &values {
                    // Includes seven-word products, zero residues, and a result of one.
                    let want = big_from_limbs(a) * big_from_limbs(b) % big_from_limbs(&m);
                    assert_eq!(big_from_limbs(&product_mod4(a, b, c)), want);
                }
            }
        }
    }

    #[test]
    fn product_blocks_carry_across_full_and_partial_windows() {
        for n in 0..=11 {
            let a = [u64::MAX; 11];
            let b = &a[..n];
            // Recursive products reuse scratch containing earlier partial products.
            let mut out = [0xdead_beef; 22];
            let len = mul(&a, b, &mut out);
            // (B^11 - 1)(B^n - 1) = B^(11+n) - B^11 - B^n + 1.
            assert_eq!(big_from_limbs(&out[..len]), big_from_limbs(&a) * big_from_limbs(b));
        }
    }

    #[test]
    fn inline_quotients_and_remainders_match_biguint() {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let edges = [1, 2, 3, 10, 1 << 63, (1 << 63) + 1, u64::MAX - 1, u64::MAX];
        for a_len in 1..=MEDIUM_LIMBS {
            for b_len in 1..=a_len.min(MEDIUM_LIMBS / 2) {
                for round in 0..24 {
                    let mut a: Vec<u64> = (0..a_len).map(|_| next()).collect();
                    let mut b: Vec<u64> = (0..b_len).map(|_| next() >> (next() % 64)).collect();
                    if round < edges.len() {
                        b[b_len - 1] = edges[round];
                        a[a_len - 1] = edges[(round + 3) % edges.len()];
                    }
                    if b[b_len - 1] == 0 {
                        b[b_len - 1] = 1;
                    }
                    if a[a_len - 1] == 0 {
                        a[a_len - 1] = 1;
                    }
                    let (x, y) = (big_from_limbs(&a), big_from_limbs(&b));
                    if x < y {
                        continue;
                    }
                    let mut q = vec![0; a_len - b_len + 1];
                    let inexact = quotient(&a, &b, &mut q);
                    assert_eq!(big_from_limbs(&q), &x / &y, "{a:x?} / {b:x?}");
                    assert_eq!(inexact, &x % &y != BigUint::ZERO, "{a:x?} / {b:x?}");
                    let mut r = vec![0; b_len];
                    let n = remainder(&a, &b, &mut r);
                    assert_eq!(big_from_limbs(&r[..n]), &x % &y, "{a:x?} % {b:x?}");
                }
            }
        }
    }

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
