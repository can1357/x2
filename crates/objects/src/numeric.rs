//! Exact-number dispatch, arbitrary-precision arithmetic and mixed comparisons.

use core::cmp::Ordering;
use core::hint::{black_box, cold_path};

use abi::Value;
use num_bigint::{BigInt as Integer, BigUint, Sign};
use num_integer::Integer as _;

use crate::compare::RichOp;
use crate::error::{Exc, PyResult, Raised};
use crate::int::magnitude::Bitwise;
use crate::number::{BinOp, UnaryOp};
use crate::runtime::Rt;
use crate::warnings;
use crate::{float, int, tuple};

/// Whether [`binary`] implements `op` for these exact int, bool or float operands: not `@`,
/// and no shift or bitwise operator with a float.
pub const fn supports(op: BinOp, a: Value, b: Value) -> bool {
    match op {
        BinOp::MatMul => false,
        BinOp::LShift | BinOp::RShift | BinOp::And | BinOp::Or | BinOp::Xor => {
            !a.is_float() && !b.is_float()
        }
        _ => true,
    }
}

/// Dispatches an operator on exact int, bool and float operands.
pub fn binary(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    if a.is_float() || b.is_float() {
        if !supports(op, a, b) {
            return Err(unsupported(rt, op, a, b));
        }
        let x = if a.is_float() {
            a.as_f64()
        } else {
            int::to_f64(rt, a)?
        };
        let y = if b.is_float() {
            b.as_f64()
        } else {
            int::to_f64(rt, b)?
        };
        return float::binary(rt, op, x, y);
    }
    if a.is_bool() && b.is_bool() {
        let boolean = match op {
            BinOp::And => Some(a.as_bool() & b.as_bool()),
            BinOp::Or => Some(a.as_bool() | b.as_bool()),
            BinOp::Xor => Some(a.as_bool() ^ b.as_bool()),
            _ => None,
        };
        if let Some(boolean) = boolean {
            return Ok(Value::from_bool(boolean));
        }
    }
    if a.is_int_or_bool() && b.is_int_or_bool() {
        let result = match op {
            BinOp::Add => a.int_add(b),
            BinOp::Sub => a.int_sub(b),
            BinOp::Mul => a.int_mul(b),
            BinOp::And => Value::int(a.as_int() & b.as_int()),
            BinOp::Or => Value::int(a.as_int() | b.as_int()),
            BinOp::Xor => Value::int(a.as_int() ^ b.as_int()),
            _ => None,
        };
        if let Some(result) = result {
            return Ok(result);
        }
        let (x, y) = (a.as_int(), b.as_int());
        match op {
            BinOp::Add => return int::from_i128(rt, i128::from(x) + i128::from(y)),
            BinOp::Sub => return int::from_i128(rt, i128::from(x) - i128::from(y)),
            BinOp::Mul => return int::from_i128(rt, i128::from(x) * i128::from(y)),
            BinOp::TrueDiv => {
                if y == 0 {
                    return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
                }
                return Ok(Value::from_f64(x as f64 / y as f64));
            }
            BinOp::Pow if y < 0 => return float::binary(rt, BinOp::Pow, x as f64, y as f64),
            BinOp::Pow => {
                if let Ok(power) = u32::try_from(y)
                    && let Some(value) = i128::from(x).checked_pow(power)
                {
                    return int::from_i128(rt, value);
                }
                return word_power(rt, int::Output::Python, x, y as u64);
            }
            BinOp::LShift if (0..=80).contains(&y) => {
                return int::from_i128(rt, i128::from(x) << y as u32);
            }
            BinOp::RShift if y >= 0 => return int::from_i64(rt, x >> y.min(63) as u32),
            BinOp::FloorDiv | BinOp::Mod | BinOp::DivMod if y != 0 => {
                let mut q = x / y;
                let mut r = x % y;
                if r != 0 && (r < 0) != (y < 0) {
                    q -= 1;
                    r += y;
                }
                if op == BinOp::FloorDiv {
                    return int::from_i64(rt, q);
                }
                if op == BinOp::Mod {
                    return int::from_i64(rt, r);
                }
                let q = int::from_i64(rt, q)?;
                let r = int::from_i64(rt, r)?;
                return tuple::from_slice(rt, &[q, r]);
            }
            _ => {}
        }
    }
    int_binary(rt, op, a, b)
}

/// Arithmetic on two exact ints, including a mixed int/bool pair.
///
/// The caller handles bool/bool separately for its three boolean-valued operators. An
/// opcode with a known operator inlines just its own scalar kernel; out-of-range inputs
/// share the limb path.
#[inline(always)]
pub fn int_binary(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    let unpack = |v: Value| {
        if v.is_int_or_bool() {
            Some(i128::from(v.as_int()))
        } else {
            crate::Gc::<int::BigInt>::exact(v)?.inline()
        }
    };
    if let Some(x) = unpack(a)
        && let Some(y) = unpack(b)
        && let Some(result) = small_binary(rt, op, x, y)
    {
        return result;
    }
    match op {
        BinOp::And => int_bitwise_fallback::<{ Bitwise::And as u8 }>(rt, a, b),
        BinOp::Or => int_bitwise_fallback::<{ Bitwise::Or as u8 }>(rt, a, b),
        BinOp::Xor => int_bitwise_fallback::<{ Bitwise::Xor as u8 }>(rt, a, b),
        BinOp::LShift => int_shift_fallback::<true>(rt, a, b),
        BinOp::RShift => int_shift_fallback::<false>(rt, a, b),
        BinOp::Add => int_add_sub_fallback::<false>(rt, a, b),
        BinOp::Sub => int_add_sub_fallback::<true>(rt, a, b),
        _ => integer_fallback::<false>(rt, int::Output::Python, op, a, b),
    }
}

#[inline(always)]
const fn bitwise_from_u8(op: u8) -> Bitwise {
    match op {
        0 => Bitwise::And,
        1 => Bitwise::Or,
        _ => Bitwise::Xor,
    }
}

#[inline(always)]
const fn binop_from_bitwise(op: u8) -> BinOp {
    match op {
        0 => BinOp::And,
        1 => BinOp::Or,
        _ => BinOp::Xor,
    }
}

const IMM_ZERO: Value = match Value::int(0) {
    Some(v) => v,
    None => unreachable!(),
};

#[inline(always)]
fn unpack_exact_small(v: Value) -> Option<i128> {
    if v.is_int() {
        Some(i128::from(v.as_int()))
    } else {
        crate::Gc::<int::BigInt>::exact(v)?.inline()
    }
}

#[inline(always)]
fn bigint_magnitude(v: &Value) -> Option<(bool, &[u64])> {
    let object = crate::Gc::<int::BigInt>::exact(*v)?;
    // SAFETY: `v` roots the immutable, non-moving payload for the borrow's lifetime.
    unsafe { &*object.as_ptr() }.magnitude()
}

#[inline(always)]
fn to_replay_abi(rt: &mut Rt, result: PyResult<Value>) -> u64 {
    match result {
        Ok(value) => value.to_bits(),
        Err(_) => {
            rt.clear_exception();
            Value::UNBOUND.to_bits()
        }
    }
}

/// Ensures an ABI result returned by a `FRESH` producer does not alias either input as an
/// inline magnitude (`>= 3` limbs), so a downstream in-place consumer owns it exclusively.
#[inline(always)]
fn ensure_fresh_abi(rt: &mut Rt, bits: u64, a: Value, b: Value) -> u64 {
    if bits == a.to_bits() || bits == b.to_bits() {
        let val = Value::from_bits(bits);
        if let Some((neg, words)) = bigint_magnitude(&val)
            && words.len() >= 3
        {
            if rt.heap().alloc_observed() {
                return Value::UNBOUND.to_bits();
            }
            let result = match int::alloc_exact_magnitude::<false>(
                rt,
                int::Output::Python.ty(rt),
                neg,
                words.len(),
            ) {
                Ok((boxed, dest)) => {
                    int::magnitude::copy_words(dest, words);
                    Ok(boxed)
                }
                Err(e) => Err(e),
            };
            black_box(val);
            return crate::to_abi(result);
        }
    }
    bits
}

/// Ensures an ABI result returned by a `FRESH` replayable producer does not alias its inputs.
#[inline(always)]
fn ensure_fresh_replay_abi(rt: &mut Rt, bits: u64, a: Value, b: Value) -> u64 {
    if bits == a.to_bits() || bits == b.to_bits() {
        let val = Value::from_bits(bits);
        if let Some((neg, words)) = bigint_magnitude(&val)
            && words.len() >= 3
        {
            let result = match int::alloc_exact_magnitude::<false>(
                rt,
                int::Output::Python.ty(rt),
                neg,
                words.len(),
            ) {
                Ok((boxed, dest)) => {
                    int::magnitude::copy_words(dest, words);
                    Ok(boxed)
                }
                Err(e) => Err(e),
            };
            black_box(val);
            return to_replay_abi(rt, result);
        }
    }
    bits
}

/// Fresh-allocating `a & b`: never returns `a` or `b` as an aliased `>= 3`-limb magnitude.
pub fn exact_int_and_fresh_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    let bits = exact_int_and_abi(rt, left, right);
    ensure_fresh_abi(rt, bits, left, right)
}

/// Fresh-allocating `a | b`: never returns `a` or `b` as an aliased `>= 3`-limb magnitude.
pub fn exact_int_or_fresh_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    let bits = exact_int_or_abi(rt, left, right);
    ensure_fresh_abi(rt, bits, left, right)
}

/// Fresh-allocating `a ^ b`: never returns `a` or `b` as an aliased `>= 3`-limb magnitude.
pub fn exact_int_xor_fresh_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    let bits = exact_int_xor_abi(rt, left, right);
    ensure_fresh_abi(rt, bits, left, right)
}

/// Fresh-allocating `a + b`: never returns `a` or `b` as an aliased `>= 3`-limb magnitude.
pub fn exact_int_add_fresh_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    let bits = exact_int_add_abi(rt, left, right);
    ensure_fresh_abi(rt, bits, left, right)
}

/// Fresh-allocating `a << b`: never returns `a` as an aliased `>= 3`-limb magnitude.
pub fn exact_int_lshift_fresh_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    let bits = exact_int_lshift_abi(rt, left, right);
    ensure_fresh_abi(rt, bits, left, right)
}

/// Fresh-allocating `a | ~b`: never returns `a` or `b` as an aliased `>= 3`-limb magnitude.
pub fn exact_int_orn_fresh_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    let bits = exact_int_orn_abi(rt, left, right);
    ensure_fresh_replay_abi(rt, bits, left, right)
}

/// Fresh-allocating `a & ~b`: never returns `a` or `b` as an aliased `>= 3`-limb magnitude.
pub fn exact_int_andn_fresh_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    let bits = exact_int_andn_abi(rt, left, right);
    ensure_fresh_replay_abi(rt, bits, left, right)
}

/// Fresh-allocating `(x << k) | y`: never returns `x` or `y` as an aliased `>= 3`-limb magnitude.
pub fn exact_int_lshift_or_fresh_abi(rt: &mut Rt, x: Value, k: Value, y: Value) -> u64 {
    let bits = exact_int_lshift_or_abi(rt, x, k, y);
    ensure_fresh_replay_abi(rt, bits, x, y)
}

/// In-place `dst & other`, reusing `dst`'s slot when `dst` is an exclusively owned
/// non-negative inline magnitude and the result stays `>= 3` limbs.
///
/// # Safety
/// `dst` must be exclusively owned by the caller (no other live reference or post-call snapshot).
pub unsafe fn exact_int_and_inplace_abi(rt: &mut Rt, dst: Value, other: Value) -> u64 {
    if !rt.heap().alloc_observed()
        && dst != other
        && let Some(dst_obj) = crate::Gc::<int::BigInt>::exact(dst)
        && let Some((false, b)) = bigint_magnitude(&other)
        // SAFETY: caller guarantees exclusive ownership of `dst_obj`.
        && let Some((false, a_len, _)) = unsafe { int::BigInt::owned_magnitude_meta(dst_obj) }
    {
        // SAFETY: exclusive ownership, `a_len <= slot_limbs`, and `dst != other`.
        let words = unsafe { int::BigInt::owned_words_mut(dst_obj, a_len) };
        let mut n = a_len.min(b.len());
        while n > 0 && (words[n - 1] & b[n - 1]) == 0 {
            n -= 1;
        }
        if n >= 3 {
            int::magnitude::and_words_inplace(&mut words[..n], &b[..n]);
            // SAFETY: exclusive ownership, `3 <= n <= a_len <= slot_limbs`.
            unsafe { int::BigInt::set_owned_magnitude(dst_obj, false, n) };
            black_box(other);
            return dst.to_bits();
        }
        let (w0, w1) = (words[0], words[1]);
        let out = int::Output::Python;
        let result = match n {
            0 => Ok(IMM_ZERO),
            1 => int::from_i128(rt, i128::from(w0 & b[0])),
            _ => int::from_two_unsigned::<false>(rt, out, false, w0 & b[0], w1 & b[1]),
        };
        black_box((dst, other));
        return crate::to_abi(result);
    }
    exact_int_and_fresh_abi(rt, dst, other)
}

/// In-place `dst | other`, reusing `dst`'s slot when both are non-negative inline magnitudes
/// and the result fits `dst`'s allocated size class.
///
/// # Safety
/// `dst` must be exclusively owned by the caller.
pub unsafe fn exact_int_or_inplace_abi(rt: &mut Rt, dst: Value, other: Value) -> u64 {
    if other == IMM_ZERO {
        return dst.to_bits();
    }
    if !rt.heap().alloc_observed()
        && dst != other
        && let Some(dst_obj) = crate::Gc::<int::BigInt>::exact(dst)
        && let Some((false, b)) = bigint_magnitude(&other)
        // SAFETY: caller guarantees exclusive ownership of `dst_obj`.
        && let Some((false, a_len, slot_limbs)) = unsafe { int::BigInt::owned_magnitude_meta(dst_obj) }
    {
        let b_len = b.len();
        let n = a_len.max(b_len);
        if n <= slot_limbs {
            let m = a_len.min(b_len);
            // SAFETY: exclusive ownership, `n <= slot_limbs`, `dst != other`.
            let words = unsafe { int::BigInt::owned_words_mut(dst_obj, n) };
            int::magnitude::or_words_inplace(&mut words[..m], &b[..m]);
            if b_len > a_len {
                int::magnitude::copy_words(&mut words[a_len..b_len], &b[a_len..b_len]);
            }
            // SAFETY: exclusive ownership, `3 <= n <= slot_limbs`.
            unsafe { int::BigInt::set_owned_magnitude(dst_obj, false, n) };
            black_box(other);
            return dst.to_bits();
        }
    }
    exact_int_or_fresh_abi(rt, dst, other)
}

/// In-place `dst ^ other`, reusing `dst`'s slot when both are non-negative inline magnitudes
/// and the result fits `dst`'s allocated size class.
///
/// # Safety
/// `dst` must be exclusively owned by the caller.
pub unsafe fn exact_int_xor_inplace_abi(rt: &mut Rt, dst: Value, other: Value) -> u64 {
    if other == IMM_ZERO {
        return dst.to_bits();
    }
    if !rt.heap().alloc_observed()
        && dst != other
        && let Some(dst_obj) = crate::Gc::<int::BigInt>::exact(dst)
        && let Some((false, b)) = bigint_magnitude(&other)
        // SAFETY: caller guarantees exclusive ownership of `dst_obj`.
        && let Some((false, a_len, slot_limbs)) = unsafe { int::BigInt::owned_magnitude_meta(dst_obj) }
    {
        let b_len = b.len();
        let max_len = a_len.max(b_len);
        if max_len <= slot_limbs {
            // SAFETY: exclusive ownership, `max_len <= slot_limbs`, `dst != other`.
            let words = unsafe { int::BigInt::owned_words_mut(dst_obj, max_len) };
            let n = if a_len == b_len {
                let mut n = a_len;
                while n > 0 && (words[n - 1] ^ b[n - 1]) == 0 {
                    n -= 1;
                }
                n
            } else {
                max_len
            };
            if n >= 3 {
                let m = a_len.min(b_len).min(n);
                int::magnitude::xor_words_inplace(&mut words[..m], &b[..m]);
                if b_len > a_len {
                    int::magnitude::copy_words(&mut words[a_len..b_len], &b[a_len..b_len]);
                }
                // SAFETY: exclusive ownership, `3 <= n <= slot_limbs`.
                unsafe { int::BigInt::set_owned_magnitude(dst_obj, false, n) };
                black_box(other);
                return dst.to_bits();
            }
        }
    }
    exact_int_xor_fresh_abi(rt, dst, other)
}

/// In-place `dst + other`, reusing `dst`'s slot when both have the same sign and the sum
/// fits `dst`'s allocated size class.
///
/// # Safety
/// `dst` must be exclusively owned by the caller.
pub unsafe fn exact_int_add_inplace_abi(rt: &mut Rt, dst: Value, other: Value) -> u64 {
    if other == IMM_ZERO {
        return dst.to_bits();
    }
    if !rt.heap().alloc_observed()
        && dst != other
        && let Some(dst_obj) = crate::Gc::<int::BigInt>::exact(dst)
        && let Some((neg_b, b)) = bigint_magnitude(&other)
        // SAFETY: caller guarantees exclusive ownership of `dst_obj`.
        && let Some((neg_a, a_len, slot_limbs)) = unsafe { int::BigInt::owned_magnitude_meta(dst_obj) }
        && neg_a == neg_b
    {
        // SAFETY: exclusive ownership, `a_len <= slot_limbs`, `dst != other`.
        let words = unsafe { int::BigInt::owned_words_mut(dst_obj, slot_limbs) };
        let cap = int::magnitude::add_capacity(&words[..a_len], b);
        if cap >= 3 && cap <= slot_limbs {
            let len = int::magnitude::add_inplace(&mut words[..cap], a_len, b);
            // SAFETY: exclusive ownership, `3 <= len <= slot_limbs`.
            unsafe { int::BigInt::set_owned_magnitude(dst_obj, neg_a, len) };
            black_box(other);
            return dst.to_bits();
        }
    }
    exact_int_add_fresh_abi(rt, dst, other)
}

/// In-place `dst << k`, reusing `dst`'s slot when `1 <= k < 64` and the shifted magnitude
/// fits `dst`'s allocated size class.
///
/// # Safety
/// `dst` must be exclusively owned by the caller.
pub unsafe fn exact_int_lshift_inplace_abi(rt: &mut Rt, dst: Value, k: Value) -> u64 {
    if k == IMM_ZERO {
        return dst.to_bits();
    }
    if !rt.heap().alloc_observed()
        && k.is_int()
        && let Some(dst_obj) = crate::Gc::<int::BigInt>::exact(dst)
    {
        let count = k.as_int();
        if count > 0
            && count < 64
            // SAFETY: caller guarantees exclusive ownership of `dst_obj`.
            && let Some((negative, a_len, slot_limbs)) = unsafe { int::BigInt::owned_magnitude_meta(dst_obj) }
        {
            let bits = count as u32;
            // SAFETY: exclusive ownership, `a_len <= slot_limbs`.
            let words = unsafe { int::BigInt::owned_words_mut(dst_obj, slot_limbs) };
            let top_carry = usize::from(words[a_len - 1] >> (64 - bits) != 0);
            let cap = a_len + top_carry;
            if cap <= slot_limbs {
                let len = int::magnitude::shift_left_bits_inplace(&mut words[..cap], a_len, bits);
                // SAFETY: exclusive ownership, `3 <= len <= slot_limbs`.
                unsafe { int::BigInt::set_owned_magnitude(dst_obj, negative, len) };
                return dst.to_bits();
            }
        }
    }
    exact_int_lshift_fresh_abi(rt, dst, k)
}

/// In-place `(dst << k) | y`, reusing `dst`'s slot when `1 <= k < 64` and the result fits
/// `dst`'s allocated size class. Never mutates `dst` if it must decline/replay (`UNBOUND`).
///
/// # Safety
/// `dst` must be exclusively owned by the caller.
pub unsafe fn exact_int_lshift_or_inplace_abi(rt: &mut Rt, dst: Value, k: Value, y: Value) -> u64 {
    if !rt.heap().alloc_observed()
        && k.is_int()
        && dst != y
        && let Some(dst_obj) = crate::Gc::<int::BigInt>::exact(dst)
    {
        let count = k.as_int();
        if count > 0
            && count < 64
            // SAFETY: caller guarantees exclusive ownership of `dst_obj`.
            && let Some((negative, a_len, slot_limbs)) = unsafe { int::BigInt::owned_magnitude_meta(dst_obj) }
        {
            let bits = count as u32;
            // SAFETY: exclusive ownership, `a_len <= slot_limbs`, `dst != y`.
            let words = unsafe { int::BigInt::owned_words_mut(dst_obj, slot_limbs) };
            let top_carry = usize::from(words[a_len - 1] >> (64 - bits) != 0);
            let shifted_len = a_len + top_carry;
            if !negative && let Some((false, b)) = bigint_magnitude(&y) {
                let cap = shifted_len.max(b.len());
                if cap <= slot_limbs {
                    let len = int::magnitude::shift_left_bits_or_pos_inplace(
                        &mut words[..cap],
                        a_len,
                        bits,
                        b,
                    );
                    // SAFETY: exclusive ownership, `3 <= len <= slot_limbs`.
                    unsafe { int::BigInt::set_owned_magnitude(dst_obj, false, len) };
                    black_box(y);
                    return dst.to_bits();
                }
            } else if y.is_int() {
                let yv = y.as_int();
                if yv >= 0
                    && (yv as u64) < (1_u64 << bits)
                    && shifted_len <= slot_limbs
                    && (!negative || yv == 0 || (words[0] << bits) != 0)
                {
                    let yw = yv as u64;
                    let len = int::magnitude::shift_left_bits_inplace(
                        &mut words[..shifted_len],
                        a_len,
                        bits,
                    );
                    if !negative {
                        words[0] |= yw;
                    } else {
                        words[0] -= yw;
                    }
                    // SAFETY: exclusive ownership, `3 <= len <= slot_limbs`.
                    unsafe { int::BigInt::set_owned_magnitude(dst_obj, negative, len) };
                    return dst.to_bits();
                }
            }
        }
    }
    exact_int_lshift_or_fresh_abi(rt, dst, k, y)
}

/// Exact Python `a & b` (`a`, `b` already verified exact immediate `int` or `BigInt`),
/// with a direct inline-magnitude fast path (no stack scratch or closures).
pub fn exact_int_and_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    if left == right {
        return left.to_bits();
    }
    if left == IMM_ZERO || right == IMM_ZERO {
        return IMM_ZERO.to_bits();
    }
    if let Some((neg_a, a)) = bigint_magnitude(&left)
        && let Some((neg_b, b)) = bigint_magnitude(&right)
    {
        let out = int::Output::Python;
        let result = match (neg_a, neg_b) {
            (false, false) => {
                let mut n = a.len().min(b.len());
                while n > 0 && (a[n - 1] & b[n - 1]) == 0 {
                    n -= 1;
                }
                match n {
                    0 => Ok(IMM_ZERO),
                    1 => int::from_i128(rt, i128::from(a[0] & b[0])),
                    2 => int::from_two_unsigned::<false>(rt, out, false, a[0] & b[0], a[1] & b[1]),
                    _ => match int::alloc_exact_magnitude::<false>(rt, out.ty(rt), false, n) {
                        Ok((boxed, dest)) => {
                            int::magnitude::and_words(dest, &a[..n], &b[..n]);
                            Ok(boxed)
                        }
                        Err(e) => Err(e),
                    },
                }
            }
            (false, true) | (true, false) => {
                let (a, b) = if !neg_a { (a, b) } else { (b, a) };
                exact_and_pos_neg(rt, a, b)
            }
            (true, true) => exact_and_neg_neg(rt, a, b),
        };
        black_box((left, right));
        return crate::to_abi(result);
    }
    exact_and_other_abi(rt, left, right)
}

#[inline(always)]
fn exact_and_pos_neg(rt: &mut Rt, a: &[u64], b: &[u64]) -> PyResult<Value> {
    let out = int::Output::Python;
    let k = if b[0] != 0 {
        0
    } else {
        b.iter().position(|&w| w != 0).expect("nonzero negative")
    };
    let mut n = a.len();
    if k >= n {
        return Ok(IMM_ZERO);
    }
    if n <= b.len() {
        while n > k + 1 && (a[n - 1] & !b[n - 1]) == 0 {
            n -= 1;
        }
        if n == k + 1 && (a[k] & !(b[k] - 1)) == 0 {
            return Ok(IMM_ZERO);
        }
    }
    match n {
        1 => int::from_i128(rt, i128::from(a[0] & !(b[0] - 1))),
        2 => {
            let lo = if k == 0 { a[0] & !(b[0] - 1) } else { 0 };
            let hi = if b.len() == 1 {
                a[1]
            } else if k == 0 {
                a[1] & !b[1]
            } else {
                a[1] & !(b[1] - 1)
            };
            int::from_two_unsigned::<false>(rt, out, false, lo, hi)
        }
        _ => {
            let (boxed, dest) = int::alloc_exact_magnitude::<false>(rt, out.ty(rt), false, n)?;
            if k > 0 {
                dest[..k].fill(0);
            }
            dest[k] = a[k] & !(b[k] - 1);
            let m = b.len().min(n);
            if m > k + 1 {
                int::magnitude::andnot_words(&mut dest[k + 1..m], &a[k + 1..m], &b[k + 1..m]);
            }
            if n > m {
                int::magnitude::copy_words(&mut dest[m..n], &a[m..n]);
            }
            Ok(boxed)
        }
    }
}

#[cold]
#[inline(never)]
fn exact_and_neg_neg(rt: &mut Rt, a: &[u64], b: &[u64]) -> PyResult<Value> {
    let out = int::Output::Python;
    int::from_fill::<false>(rt, out.ty(rt), true, a.len().max(b.len()) + 1, |dest| {
        int::magnitude::bitwise_and_neg_neg(a, b, dest)
    })
}

#[inline(never)]
fn exact_and_other_abi(rt: &mut Rt, a: Value, b: Value) -> u64 {
    if let Some(x) = unpack_exact_small(a)
        && let Some(y) = unpack_exact_small(b)
    {
        return crate::to_abi(int::from_i128(rt, x & y));
    }
    crate::to_abi(int_bitwise_exact::<{ Bitwise::And as u8 }>(rt, a, b))
}

/// Exact Python `a | b` for verified exact `int`/`BigInt` operands.
pub fn exact_int_or_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    if left == right || right == IMM_ZERO {
        return left.to_bits();
    }
    if left == IMM_ZERO {
        return right.to_bits();
    }
    if let Some((neg_a, a)) = bigint_magnitude(&left)
        && let Some((neg_b, b)) = bigint_magnitude(&right)
    {
        let out = int::Output::Python;
        let result = match (neg_a, neg_b) {
            (false, false) => {
                let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
                let (m, n) = (b.len(), a.len());
                if n >= 3 {
                    match int::alloc_exact_magnitude::<false>(rt, out.ty(rt), false, n) {
                        Ok((boxed, dest)) => {
                            let (dest_lo, dest_hi) = dest.split_at_mut(m);
                            let (a_lo, a_hi) = a.split_at(m);
                            int::magnitude::or_words(dest_lo, a_lo, b);
                            int::magnitude::copy_words(dest_hi, a_hi);
                            Ok(boxed)
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    int::from_two_unsigned::<false>(rt, out, false, a[0] | b[0], a[1] | b[1])
                }
            }
            (false, true) | (true, false) => {
                let (a, b) = if !neg_a { (a, b) } else { (b, a) };
                exact_or_pos_neg(rt, a, b)
            }
            (true, true) => exact_or_neg_neg(rt, a, b),
        };
        black_box((left, right));
        return crate::to_abi(result);
    }
    exact_or_other_abi(rt, left, right)
}

#[inline(always)]
fn exact_or_pos_neg(rt: &mut Rt, a: &[u64], b: &[u64]) -> PyResult<Value> {
    let out = int::Output::Python;
    let k = if b[0] != 0 {
        0
    } else {
        b.iter().position(|&w| w != 0).expect("nonzero negative")
    };
    let mut n = b.len();
    while n > k + 1 && (b[n - 1] & !a.get(n - 1).copied().unwrap_or(0)) == 0 {
        n -= 1;
    }
    if n >= 3 && n > k + 1 {
        let (boxed, dest) = int::alloc_exact_magnitude::<false>(rt, out.ty(rt), true, n)?;
        int::magnitude::bitwise_or_pos_neg_n(a, b, k, n, dest);
        Ok(boxed)
    } else {
        exact_or_pos_neg_fill(rt, a, b, k, n)
    }
}

#[cold]
#[inline(never)]
fn exact_or_pos_neg_fill(rt: &mut Rt, a: &[u64], b: &[u64], k: usize, n: usize) -> PyResult<Value> {
    let out = int::Output::Python;
    int::from_fill::<false>(rt, out.ty(rt), true, n, |dest| {
        int::magnitude::bitwise_or_pos_neg_n(a, b, k, n, dest)
    })
}

#[cold]
#[inline(never)]
fn exact_or_neg_neg(rt: &mut Rt, a: &[u64], b: &[u64]) -> PyResult<Value> {
    let out = int::Output::Python;
    int::from_fill::<false>(rt, out.ty(rt), true, a.len().min(b.len()), |dest| {
        int::magnitude::bitwise_or_neg_neg(a, b, dest)
    })
}

#[inline(never)]
fn exact_or_other_abi(rt: &mut Rt, a: Value, b: Value) -> u64 {
    if let Some(x) = unpack_exact_small(a)
        && let Some(y) = unpack_exact_small(b)
    {
        return crate::to_abi(int::from_i128(rt, x | y));
    }
    crate::to_abi(int_bitwise_exact::<{ Bitwise::Or as u8 }>(rt, a, b))
}

/// Exact Python `a ^ b` for verified exact `int`/`BigInt` operands.
pub fn exact_int_xor_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    if left == right {
        return IMM_ZERO.to_bits();
    }
    if right == IMM_ZERO {
        return left.to_bits();
    }
    if left == IMM_ZERO {
        return right.to_bits();
    }
    if let Some((false, a)) = bigint_magnitude(&left)
        && let Some((false, b)) = bigint_magnitude(&right)
    {
        let out = int::Output::Python;
        let result = if a.len() == b.len() {
            let mut n = a.len();
            while n > 0 && (a[n - 1] ^ b[n - 1]) == 0 {
                n -= 1;
            }
            match n {
                0 => Ok(IMM_ZERO),
                1 => int::from_i128(rt, i128::from(a[0] ^ b[0])),
                2 => int::from_two_unsigned::<false>(rt, out, false, a[0] ^ b[0], a[1] ^ b[1]),
                _ => match int::alloc_exact_magnitude::<false>(rt, out.ty(rt), false, n) {
                    Ok((boxed, dest)) => {
                        int::magnitude::xor_words(dest, &a[..n], &b[..n]);
                        Ok(boxed)
                    }
                    Err(e) => Err(e),
                },
            }
        } else {
            let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
            let (m, n) = (b.len(), a.len());
            match int::alloc_exact_magnitude::<false>(rt, out.ty(rt), false, n) {
                Ok((boxed, dest)) => {
                    let (dest_lo, dest_hi) = dest.split_at_mut(m);
                    let (a_lo, a_hi) = a.split_at(m);
                    int::magnitude::xor_words(dest_lo, a_lo, b);
                    int::magnitude::copy_words(dest_hi, a_hi);
                    Ok(boxed)
                }
                Err(e) => Err(e),
            }
        };
        black_box((left, right));
        return crate::to_abi(result);
    }
    exact_xor_other_abi(rt, left, right)
}

#[inline(never)]
fn exact_xor_other_abi(rt: &mut Rt, a: Value, b: Value) -> u64 {
    if let Some(x) = unpack_exact_small(a)
        && let Some(y) = unpack_exact_small(b)
    {
        return crate::to_abi(int::from_i128(rt, x ^ y));
    }
    crate::to_abi(int_bitwise_exact::<{ Bitwise::Xor as u8 }>(rt, a, b))
}

/// Exact Python `a << b` for verified exact `int`/`BigInt` operands.
pub fn exact_int_lshift_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    if right == IMM_ZERO {
        return left.to_bits();
    }
    if right.is_int() {
        let count = right.as_int();
        if count > 0 && count < 64 && let Some((negative, a)) = bigint_magnitude(&left) {
            let bits = count as u32;
            let top_carry = usize::from(a[a.len() - 1] >> (64 - bits) != 0);
            let capacity = a.len() + top_carry;
            if (3..=int::INLINE_LIMBS).contains(&capacity) {
                let ty = int::Output::Python.ty(rt);
                let result = match int::alloc_exact_magnitude::<false>(rt, ty, negative, capacity) {
                    Ok((boxed, dest)) => {
                        let len = int::magnitude::shift_left(a, count as usize, dest);
                        debug_assert_eq!(len, capacity);
                        Ok(boxed)
                    }
                    Err(e) => Err(e),
                };
                black_box(left);
                return crate::to_abi(result);
            }
        }
    }
    exact_lshift_other_abi(rt, left, right)
}

#[inline(never)]
fn exact_lshift_other_abi(rt: &mut Rt, a: Value, b: Value) -> u64 {
    if let Some(x) = unpack_exact_small(a)
        && let Some(y) = unpack_exact_small(b)
        && let Some(result) = small_binary(rt, BinOp::LShift, x, y)
    {
        return crate::to_abi(result);
    }
    crate::to_abi(int_shift_fallback::<true>(rt, a, b))
}

/// Exact Python `a >> b` for verified exact `int`/`BigInt` operands.
pub fn exact_int_rshift_abi(rt: &mut Rt, a: Value, b: Value) -> u64 {
    if let Some(x) = unpack_exact_small(a)
        && let Some(y) = unpack_exact_small(b)
        && let Some(result) = small_binary(rt, BinOp::RShift, x, y)
    {
        return crate::to_abi(result);
    }
    exact_shift_abi::<false>(rt, a, b)
}

/// Exact Python `a + b` for verified exact `int`/`BigInt` operands.
pub fn exact_int_add_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    if right == IMM_ZERO {
        return left.to_bits();
    }
    if left == IMM_ZERO {
        return right.to_bits();
    }
    if let Some((neg_a, a)) = bigint_magnitude(&left)
        && let Some((neg_b, b)) = bigint_magnitude(&right)
        && neg_a == neg_b
    {
        let ty = int::Output::Python.ty(rt);
        if let (Some(a4), Some(b4)) = (a.as_array::<4>(), b.as_array::<4>()) {
            let result = int::sum4::<false>(rt, ty, neg_a, a4, b4);
            black_box((left, right));
            return crate::to_abi(result);
        }
        let max_len = a.len().max(b.len());
        if max_len >= 3 && int::magnitude::add_capacity(a, b) == max_len {
            let result = match int::alloc_exact_magnitude::<false>(rt, ty, neg_a, max_len) {
                Ok((boxed, dest)) => {
                    let len = int::magnitude::add(a, b, dest);
                    debug_assert_eq!(len, max_len);
                    Ok(boxed)
                }
                Err(e) => Err(e),
            };
            black_box((left, right));
            return crate::to_abi(result);
        }
    }
    exact_add_other_abi(rt, left, right)
}

#[inline(never)]
fn exact_add_other_abi(rt: &mut Rt, a: Value, b: Value) -> u64 {
    if let Some(x) = unpack_exact_small(a)
        && let Some(y) = unpack_exact_small(b)
        && let Some(sum) = x.checked_add(y)
    {
        return crate::to_abi(int::from_i128(rt, sum));
    }
    crate::to_abi(int_add_sub_fallback::<false>(rt, a, b))
}

/// Exact Python `a - b` for verified exact `int`/`BigInt` operands.
pub fn exact_int_sub_abi(rt: &mut Rt, a: Value, b: Value) -> u64 {
    if let Some(x) = unpack_exact_small(a)
        && let Some(y) = unpack_exact_small(b)
        && let Some(diff) = x.checked_sub(y)
    {
        return crate::to_abi(int::from_i128(rt, diff));
    }
    exact_add_sub_abi::<true>(rt, a, b)
}

/// Exact Python `a | ~b` for verified exact `int`/`BigInt` operands without allocating `~b`.
/// On allocation error clears the exception and returns `UNBOUND` to replay from `~b`.
pub fn exact_int_orn_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    if let Some((neg_b, b)) = bigint_magnitude(&right) {
        if let Some((false, a)) = bigint_magnitude(&left) {
            let result = if !neg_b {
                exact_orn_pos_pos(rt, a, b)
            } else {
                exact_orn_pos_neg(rt, a, b)
            };
            black_box((left, right));
            return to_replay_abi(rt, result);
        }
        if left.is_int() {
            let v = left.as_int();
            if v >= 0 {
                let word = [v as u64];
                let a = if v == 0 { &[][..] } else { &word[..] };
                let result = if !neg_b {
                    exact_orn_pos_pos(rt, a, b)
                } else {
                    exact_orn_pos_neg(rt, a, b)
                };
                black_box(right);
                return to_replay_abi(rt, result);
            }
        }
    }
    exact_orn_other_abi(rt, left, right)
}

#[inline(always)]
fn exact_orn_pos_pos(rt: &mut Rt, a: &[u64], b: &[u64]) -> PyResult<Value> {
    let out = int::Output::Python;
    let mut n = b.len();
    while n > 0 && (b[n - 1] & !a.get(n - 1).copied().unwrap_or(0)) == 0 {
        n -= 1;
    }
    if n == 0 {
        return out.word(rt, -1);
    }
    let top = b[n - 1] & !a.get(n - 1).copied().unwrap_or(0);
    if top != u64::MAX {
        match n {
            1 => out.word(rt, -i128::from(top + 1)),
            2 => {
                let r0 = b[0] & !a.first().copied().unwrap_or(0);
                let (lo, c) = r0.overflowing_add(1);
                let hi = top + u64::from(c);
                int::from_two_unsigned::<false>(rt, out, true, lo, hi)
            }
            _ => {
                let (boxed, dest) = int::alloc_exact_magnitude::<false>(rt, out.ty(rt), true, n)?;
                let len = int::magnitude::bitwise_orn_pos_pos_n(a, b, n, dest);
                debug_assert_eq!(len, n);
                Ok(boxed)
            }
        }
    } else {
        exact_orn_pos_pos_fill(rt, a, b, n)
    }
}

#[cold]
#[inline(never)]
fn exact_orn_pos_pos_fill(rt: &mut Rt, a: &[u64], b: &[u64], n: usize) -> PyResult<Value> {
    int::from_fill::<false>(rt, int::Output::Python.ty(rt), true, n + 1, |dest| {
        int::magnitude::bitwise_orn_pos_pos_n(a, b, n, dest)
    })
}

#[inline(always)]
fn exact_orn_pos_neg(rt: &mut Rt, a: &[u64], b: &[u64]) -> PyResult<Value> {
    let out = int::Output::Python;
    let k = if b[0] != 0 {
        0
    } else {
        b.iter().position(|&w| w != 0).expect("nonzero negative")
    };
    let n = a.len().max(b.len());
    if n >= 3 && (a.len() == n || b[n - 1] > 1 || k < n - 1) {
        let (boxed, dest) = int::alloc_exact_magnitude::<false>(rt, out.ty(rt), false, n)?;
        let len = int::magnitude::bitwise_orn_pos_neg(a, b, k, dest);
        debug_assert_eq!(len, n);
        Ok(boxed)
    } else {
        exact_orn_pos_neg_fill(rt, a, b, k, n)
    }
}

#[cold]
#[inline(never)]
fn exact_orn_pos_neg_fill(rt: &mut Rt, a: &[u64], b: &[u64], k: usize, n: usize) -> PyResult<Value> {
    int::from_fill::<false>(rt, int::Output::Python.ty(rt), false, n, |dest| {
        int::magnitude::bitwise_orn_pos_neg(a, b, k, dest)
    })
}

#[inline(never)]
fn exact_orn_other_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    let result = exact_int_orn_general(rt, left, right);
    to_replay_abi(rt, result)
}

fn exact_int_orn_general(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    if let Some(x) = unpack_exact_small(left)
        && let Some(y) = unpack_exact_small(right)
    {
        return int::from_i128(rt, x | !y);
    }
    let out = int::Output::Python;
    let (mut low_a, mut low_b) = ([0; 2], [0; 2]);
    let Some((neg_a, a)) = int::exact_limbs(&left, &mut low_a) else {
        let inv = unary_as(rt, out, UnaryOp::Invert, right)?;
        return int_binary(rt, BinOp::Or, left, inv);
    };
    let Some((neg_b, b)) = int::exact_limbs(&right, &mut low_b) else {
        let inv = unary_as(rt, out, UnaryOp::Invert, right)?;
        return int_binary(rt, BinOp::Or, left, inv);
    };
    let result = match (neg_a, neg_b) {
        (false, false) => exact_orn_pos_pos(rt, a, b),
        (false, true) => {
            if b == [1] {
                out.convert(rt, left)
            } else {
                exact_orn_pos_neg(rt, a, b)
            }
        }
        (true, false) => {
            if b.is_empty() || a == [1] {
                out.word(rt, -1)
            } else {
                let capacity = (b.len() + 1).min(a.len());
                int::from_fill::<false>(rt, out.ty(rt), true, capacity, |dest| {
                    int::magnitude::bitwise_orn_neg_pos(a, b, dest)
                })
            }
        }
        (true, true) => {
            if a == [1] {
                out.word(rt, -1)
            } else if b == [1] {
                out.convert(rt, left)
            } else {
                int::from_fill::<false>(rt, out.ty(rt), true, a.len(), |dest| {
                    int::magnitude::bitwise_orn_neg_neg(a, b, dest)
                })
            }
        }
    };
    black_box((left, right));
    result
}

/// Exact Python `a & ~b` for verified exact `int`/`BigInt` operands without allocating `~b`.
/// On allocation error clears the exception and returns `UNBOUND` to replay from `~b`.
pub fn exact_int_andn_abi(rt: &mut Rt, left: Value, right: Value) -> u64 {
    let result = exact_int_andn(rt, left, right);
    to_replay_abi(rt, result)
}

fn exact_int_andn(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    if let Some(x) = unpack_exact_small(left)
        && let Some(y) = unpack_exact_small(right)
    {
        return int::from_i128(rt, x & !y);
    }
    let out = int::Output::Python;
    let (mut low_a, mut low_b) = ([0; 2], [0; 2]);
    let Some((neg_a, a)) = int::exact_limbs(&left, &mut low_a) else {
        let inv = unary_as(rt, out, UnaryOp::Invert, right)?;
        return int_binary(rt, BinOp::And, left, inv);
    };
    let Some((neg_b, b)) = int::exact_limbs(&right, &mut low_b) else {
        let inv = unary_as(rt, out, UnaryOp::Invert, right)?;
        return int_binary(rt, BinOp::And, left, inv);
    };
    let result = exact_andn_limbs(rt, out, left, (neg_a, a), (neg_b, b));
    black_box((left, right));
    result
}

#[inline(always)]
fn exact_andn_limbs(
    rt: &mut Rt,
    out: int::Output,
    left: Value,
    (neg_a, a): (bool, &[u64]),
    (neg_b, b): (bool, &[u64]),
) -> PyResult<Value> {
    use int::magnitude::{
        bitwise_andn_neg_neg, bitwise_andn_neg_pos, bitwise_andn_pos_neg, copy_words,
    };

    match (neg_a, neg_b) {
        (false, false) => {
            let mut n = a.len();
            while n > 0 && (a[n - 1] & !b.get(n - 1).copied().unwrap_or(0)) == 0 {
                n -= 1;
            }
            match n {
                0 => out.word(rt, 0),
                1 => out.word(rt, i128::from(a[0] & !b.first().copied().unwrap_or(0))),
                2 => {
                    let lo = a[0] & !b.first().copied().unwrap_or(0);
                    let hi = a[1] & !b.get(1).copied().unwrap_or(0);
                    int::from_two_unsigned::<false>(rt, out, false, lo, hi)
                }
                _ => {
                    let (boxed, dest) = int::alloc_exact_magnitude::<false>(rt, out.ty(rt), false, n)?;
                    let m = b.len().min(n);
                    for i in 0..m {
                        dest[i] = a[i] & !b[i];
                    }
                    if n > m {
                        copy_words(&mut dest[m..n], &a[m..n]);
                    }
                    Ok(boxed)
                }
            }
        }
        (false, true) => {
            let m = a.len().min(b.len());
            if m == 0 || b == [1] {
                return out.word(rt, 0);
            }
            int::from_fill::<false>(rt, out.ty(rt), false, m, |dest| {
                bitwise_andn_pos_neg(a, b, dest)
            })
        }
        (true, false) => {
            if b.is_empty() {
                return out.convert(rt, left);
            }
            let capacity = a.len().max(b.len()) + 1;
            int::from_fill::<false>(rt, out.ty(rt), true, capacity, |dest| {
                bitwise_andn_neg_pos(a, b, dest)
            })
        }
        (true, true) => {
            if b == [1] {
                return out.word(rt, 0);
            }
            int::from_fill::<false>(rt, out.ty(rt), false, b.len(), |dest| {
                bitwise_andn_neg_neg(a, b, dest)
            })
        }
    }
}

/// Exact Python `(x << k) | y` for verified exact `int`/`BigInt` operands without
/// allocating the intermediate shifted integer when `k >= 0` and either both operands are
/// non-negative inline magnitudes or `0 <= y < 2^k`.
/// On error clears the exception and returns `UNBOUND` to replay from `x << k`.
pub fn exact_int_lshift_or_abi(rt: &mut Rt, x: Value, k: Value, y: Value) -> u64 {
    if k.is_int() {
        let count = k.as_int();
        if count > 0 {
            let count = count as usize;
            if let Some((negative, a)) = bigint_magnitude(&x) {
                if !negative && let Some((false, b)) = bigint_magnitude(&y) {
                    let bits = (count % 64) as u32;
                    let top_carry = usize::from(bits != 0 && a[a.len() - 1] >> (64 - bits) != 0);
                    if let Some(shifted_len) = a.len().checked_add(count / 64 + top_carry) {
                        let capacity = shifted_len.max(b.len());
                        if (3..=int::INLINE_LIMBS).contains(&capacity) {
                            let ty = int::Output::Python.ty(rt);
                            let result = match int::alloc_exact_magnitude::<false>(rt, ty, false, capacity) {
                                Ok((boxed, dest)) => {
                                    int::magnitude::shift_left_or_pos(a, count, b, dest);
                                    Ok(boxed)
                                }
                                Err(e) => Err(e),
                            };
                            black_box((x, y));
                            return to_replay_abi(rt, result);
                        }
                    }
                } else if y.is_int() && count < 64 {
                    let yv = y.as_int();
                    let bits = count as u32;
                    if yv >= 0 && (yv as u64) < (1_u64 << bits) {
                        let yw = yv as u64;
                        let top_carry = usize::from(a[a.len() - 1] >> (64 - bits) != 0);
                        let capacity = a.len() + top_carry;
                        if (3..=int::INLINE_LIMBS).contains(&capacity)
                            && (!negative || yw == 0 || (a[0] << bits) != 0)
                        {
                            let ty = int::Output::Python.ty(rt);
                            let result = match int::alloc_exact_magnitude::<false>(rt, ty, negative, capacity) {
                                Ok((boxed, dest)) => {
                                    let inv = 64 - bits;
                                    let n = a.len();
                                    let lo = a[0] << bits;
                                    dest[0] = if !negative { lo | yw } else { lo - yw };
                                    let mut carry = a[0] >> inv;
                                    for i in 1..n {
                                        let limb = a[i];
                                        dest[i] = (limb << bits) | carry;
                                        carry = limb >> inv;
                                    }
                                    if carry != 0 {
                                        dest[n] = carry;
                                    }
                                    Ok(boxed)
                                }
                                Err(e) => Err(e),
                            };
                            black_box(x);
                            return to_replay_abi(rt, result);
                        }
                    }
                }
            }
        }
    }
    exact_lshift_or_other_abi(rt, x, k, y)
}

#[inline(never)]
fn exact_lshift_or_other_abi(rt: &mut Rt, x: Value, k: Value, y: Value) -> u64 {
    let result = exact_int_lshift_or_general(rt, x, k, y);
    to_replay_abi(rt, result)
}

fn exact_int_lshift_or_general(rt: &mut Rt, x: Value, k: Value, y: Value) -> PyResult<Value> {
    let out = int::Output::Python;
    let Some(count) = k.is_int().then(|| k.as_int()).and_then(|v| usize::try_from(v).ok()) else {
        let shifted = int_binary(rt, BinOp::LShift, x, k)?;
        return int_binary(rt, BinOp::Or, shifted, y);
    };
    if count == 0 {
        return int_binary(rt, BinOp::Or, x, y);
    }
    if let Some(xv) = unpack_exact_small(x)
        && let Some(yv) = unpack_exact_small(y)
        && count < 128
    {
        let shifted = xv.wrapping_shl(count as u32);
        if shifted >> count == xv {
            return int::from_i128(rt, shifted | yv);
        }
    }
    let y_word = if y.is_int() {
        u64::try_from(y.as_int()).ok()
    } else if let Some(yv) = crate::Gc::<int::BigInt>::exact(y).and_then(|o| o.inline()) {
        u64::try_from(yv).ok()
    } else {
        None
    };
    if let Some(yw) = y_word
        && (count >= 64 || yw < (1_u64 << count))
    {
        let mut low = [0; 2];
        if let Some((negative, a)) = int::exact_limbs(&x, &mut low) {
            let Some(&top) = a.last() else {
                return out.word(rt, i128::from(yw));
            };
            let bits = (count % 64) as u32;
            let top_carry = usize::from(bits != 0 && top >> (64 - bits) != 0);
            if let Some(capacity) = a
                .len()
                .checked_add(count / 64 + top_carry)
                .filter(|&n| n <= int::INLINE_LIMBS)
            {
                let result = if !negative {
                    int::from_fill::<false>(rt, out.ty(rt), false, capacity, |dest| {
                        let len = int::magnitude::shift_left(a, count, dest);
                        dest[0] |= yw;
                        len
                    })
                } else if yw == 0 {
                    int::from_fill::<false>(rt, out.ty(rt), true, capacity, |dest| {
                        int::magnitude::shift_left(a, count, dest)
                    })
                } else {
                    int::from_fill::<false>(rt, out.ty(rt), true, capacity, |dest| {
                        int::magnitude::shift_left_sub_word(a, count, yw, dest)
                    })
                };
                black_box(x);
                return result;
            }
        }
    }
    let shifted = int_binary(rt, BinOp::LShift, x, k)?;
    int_binary(rt, BinOp::Or, shifted, y)
}

#[inline(never)]
fn exact_shift_abi<const LEFT_SHIFT: bool>(rt: &mut Rt, a: Value, b: Value) -> u64 {
    crate::to_abi(int_shift_fallback::<LEFT_SHIFT>(rt, a, b))
}

#[inline(never)]
fn exact_add_sub_abi<const SUB: bool>(rt: &mut Rt, a: Value, b: Value) -> u64 {
    crate::to_abi(int_add_sub_fallback::<SUB>(rt, a, b))
}

#[inline(always)]
fn int_bitwise_exact<const OP: u8>(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    let (mut low_a, mut low_b) = ([0; 2], [0; 2]);
    let Some((neg_a, wa)) = int::exact_limbs(&a, &mut low_a) else {
        return wide_binary::<false>(rt, int::Output::Python, const { binop_from_bitwise(OP) }, a, b);
    };
    let Some((neg_b, wb)) = int::exact_limbs(&b, &mut low_b) else {
        return wide_binary::<false>(rt, int::Output::Python, const { binop_from_bitwise(OP) }, a, b);
    };
    let result = medium_bitwise_limbs::<false, OP>(rt, int::Output::Python, a, (neg_a, wa), b, (neg_b, wb));
    black_box((a, b));
    result
}

#[inline(never)]
fn int_bitwise_fallback<const OP: u8>(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    if let Some(result) = medium_bitwise_op::<false, OP>(rt, int::Output::Python, a, b) {
        return result;
    }
    wide_binary::<false>(rt, int::Output::Python, binop_from_bitwise(OP), a, b)
}

#[inline(never)]
fn int_shift_fallback<const LEFT_SHIFT: bool>(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    if let Some(result) = medium_shift::<false, LEFT_SHIFT>(rt, int::Output::Python, a, b) {
        return result;
    }
    wide_binary::<false>(
        rt,
        int::Output::Python,
        if LEFT_SHIFT { BinOp::LShift } else { BinOp::RShift },
        a,
        b,
    )
}

#[inline(never)]
fn int_add_sub_fallback<const SUB: bool>(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    let out = int::Output::Python;
    let (mut low_a, mut low_b) = ([0; 2], [0; 2]);
    let Some((neg_a, a)) = int::limbs(&left, &mut low_a) else {
        return wide_binary::<false>(rt, out, if SUB { BinOp::Sub } else { BinOp::Add }, left, right);
    };
    let Some((neg_b, b)) = int::limbs(&right, &mut low_b) else {
        return wide_binary::<false>(rt, out, if SUB { BinOp::Sub } else { BinOp::Add }, left, right);
    };
    if SUB && left == right {
        return out.word(rt, 0);
    }
    if b.is_empty() {
        return out.convert(rt, left);
    }
    if a.is_empty() {
        return if SUB {
            unary_as(rt, out, UnaryOp::Neg, right)
        } else {
            out.convert(rt, right)
        };
    }
    let neg_b = neg_b ^ SUB;
    let ty = out.ty(rt);
    let result = if let (Some(a4), Some(b4)) = (a.as_array::<4>(), b.as_array::<4>()) {
        if neg_a == neg_b {
            int::sum4::<false>(rt, ty, neg_a, a4, b4)
        } else {
            let (words, borrow) = int::magnitude::sub4(a4, b4);
            let (words, negative) = if borrow {
                (int::magnitude::sub4(b4, a4).0, neg_b)
            } else {
                (words, neg_a)
            };
            int::four_words::<false>(rt, ty, negative, words)
        }
    } else {
        sum_words::<false>(rt, ty, neg_a, a, neg_b, b)
    };
    black_box((left, right));
    result
}

/// Exact integer operation returning a boxed primitive, with division truncated toward
/// zero. The same kernel implements Python's canonical int with flooring division.
pub fn truncating_integer_op(
    rt: &mut Rt, ty: crate::Gc<crate::Type>, op: BinOp, a: Value, b: Value,
) -> PyResult<Value> {
    let out = int::Output::Js(ty);
    if let Some(x) = int::operand_small(a)
        && let Some(y) = int::operand_small(b)
        && let Some(result) = small_op::<true>(rt, out, op, x, y)
    {
        return result;
    }
    integer_fallback::<true>(rt, out, op, a, b)
}

#[inline(never)]
fn integer_fallback<const TRUNCATE: bool>(
    rt: &mut Rt, out: int::Output, op: BinOp, a: Value, b: Value,
) -> PyResult<Value> {
    if let Some(result) = medium_binary::<TRUNCATE>(rt, out, op, a, b) {
        return result;
    }
    wide_binary::<TRUNCATE>(rt, out, op, a, b)
}

/// [`integer_fallback`] beyond the inline-digit kernels, kept out of their frame.
#[inline(never)]
fn wide_binary<const TRUNCATE: bool>(
    rt: &mut Rt, out: int::Output, op: BinOp, a: Value, b: Value,
) -> PyResult<Value> {
    if op == BinOp::MatMul {
        return Err(unsupported(rt, op, a, b));
    }
    if op == BinOp::Mul && a == b {
        return int::with_big(a, |x| out.big(rt, Integer::from(int::magnitude::wide_square(x.magnitude()))));
    }
    if op == BinOp::FloorDiv && b.is_int() {
        let divisor = b.as_int();
        if divisor.unsigned_abs().is_power_of_two() {
            let shift = divisor.unsigned_abs().trailing_zeros();
            return int::with_big(a, |x| {
                let negative = (x.sign() == Sign::Minus) != (divisor < 0);
                let mut q = x.magnitude() >> shift;
                if !TRUNCATE && negative && x.trailing_zeros().is_some_and(|zeros| zeros < u64::from(shift)) {
                    q += 1_u32;
                }
                out.big(rt, Integer::from_biguint(if negative { Sign::Minus } else { Sign::Plus }, q))
            });
        }
    }
    if op == BinOp::Mul {
        let pair = if a.is_int_or_bool() {
            Some((a.as_int(), b))
        } else if b.is_int_or_bool() {
            Some((b.as_int(), a))
        } else {
            None
        };
        if let Some((scalar, other)) = pair {
            return match scalar {
                0 => out.word(rt, 0),
                1 => out.convert(rt, other),
                _ => int::with_big(other, |x| out.big(rt, x * scalar)),
            };
        }
        let mut low_a = [0; 2];
        if let Some((neg_a, words)) = int::limbs(&a, &mut low_a) {
            if words.is_empty() {
                return out.word(rt, 0);
            }
            let result = int::with_big(b, |y| {
                let sign = if neg_a != (y.sign() == Sign::Minus) {
                    Sign::Minus
                } else {
                    Sign::Plus
                };
                let mag = int::magnitude::multiply_mixed(words, y.magnitude());
                out.big(rt, Integer::from_biguint(sign, mag))
            });
            black_box(a);
            return result;
        }
        let mut low_b = [0; 2];
        if let Some((neg_b, words)) = int::limbs(&b, &mut low_b) {
            if words.is_empty() {
                return out.word(rt, 0);
            }
            let result = int::with_big(a, |x| {
                let sign = if (x.sign() == Sign::Minus) != neg_b {
                    Sign::Minus
                } else {
                    Sign::Plus
                };
                let mag = int::magnitude::multiply_mixed(words, x.magnitude());
                out.big(rt, Integer::from_biguint(sign, mag))
            });
            black_box(b);
            return result;
        }
    }
    int::with_big(a, |x| int::with_big(b, |y| integer_binary(rt, out, op, a, x, y, TRUNCATE)))
}

/// `+`, `-`, `*`, `//`, `%` and `** 2` on exact ints whose digits are inline: the result is
/// computed straight into the one Python integer allocated (`int::from_fill`). `None` for
/// other operators and for wide operands.
#[inline(always)]
fn medium_binary<const TRUNCATE: bool>(rt: &mut Rt, out: int::Output, op: BinOp, left: Value, right: Value) -> Option<PyResult<Value>> {
    // Multiplication by a single native word needs neither a second limb view nor a
    // schoolbook matrix. Powers of two are a shift of the magnitude, independent of sign.
    if op == BinOp::Mul && (left.is_int_or_bool() || right.is_int_or_bool()) {
        let (scalar, other) = if right.is_int_or_bool() {
            (right.as_int(), left)
        } else {
            (left.as_int(), right)
        };
        let mut low = [0; 2];
        let (neg, words) = int::limbs(&other, &mut low)?;
        return Some(scale_words::<TRUNCATE>(rt, out, other, neg, words, scalar));
    }
    let (op, square) = match op {
        BinOp::And => return medium_bitwise_op::<TRUNCATE, { Bitwise::And as u8 }>(rt, out, left, right),
        BinOp::Or => return medium_bitwise_op::<TRUNCATE, { Bitwise::Or as u8 }>(rt, out, left, right),
        BinOp::Xor => return medium_bitwise_op::<TRUNCATE, { Bitwise::Xor as u8 }>(rt, out, left, right),
        BinOp::LShift => return medium_shift::<TRUNCATE, true>(rt, out, left, right),
        BinOp::RShift => return medium_shift::<TRUNCATE, false>(rt, out, left, right),
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::FloorDiv | BinOp::Mod => (op, false),
        BinOp::Pow if right == Value::int(2)? => (BinOp::Mul, true),
        _ => return None,
    };
    let (mut low_a, mut low_b) = ([0; 2], [0; 2]);
    let (neg_a, a) = int::limbs(&left, &mut low_a)?;
    let (neg_b, b) = int::limbs(if square { &left } else { &right }, &mut low_b)?;
    let rhs = if square { left } else { right };
    if matches!(op, BinOp::Mul | BinOp::FloorDiv | BinOp::Mod)
        && (a.len() > int::MEDIUM_LIMBS || b.len() > int::MEDIUM_LIMBS)
    {
        return Some(large_inline_arithmetic::<TRUNCATE>(
            rt,
            out,
            op,
            (left, neg_a, a),
            (rhs, neg_b, b),
        ));
    }
    if let Some(b4) = b.as_array::<4>()
        && let Some(result) = four_limb::<TRUNCATE>(rt, out, op, (left, neg_a, a), (rhs, neg_b, b4))
    {
        return Some(result);
    }
    Some(magnitude_arithmetic::<TRUNCATE>(rt, out, op, (left, neg_a, a), (rhs, neg_b, b)))
}

/// `+`, `-` and `*` of two four-limb magnitudes, and `%` by a four-limb `2^256 - c`: the
/// fixed-width kernels and constant result sizes of 256-bit field arithmetic. `None` sends
/// any other operator or shape to [`magnitude_arithmetic`].
#[inline(always)]
fn four_limb<const TRUNCATE: bool>(
    rt: &mut Rt, out: int::Output, op: BinOp, (left, neg_a, a): (Value, bool, &[u64]),
    (right, neg_b, b): (Value, bool, &[u64; 4]),
) -> Option<PyResult<Value>> {
    use int::magnitude::{radix_complement4, remainder_mod4, sub_from};

    let ty = out.ty(rt);
    let result = match op {
        BinOp::Add | BinOp::Sub => {
            let a = a.as_array::<4>()?;
            let neg_b = neg_b ^ (op == BinOp::Sub);
            if neg_a == neg_b {
                int::sum4::<TRUNCATE>(rt, ty, neg_a, a, b)
            } else {
                let (words, borrow) = int::magnitude::sub4(a, b);
                let (words, negative) = if borrow {
                    (int::magnitude::sub4(b, a).0, neg_b)
                } else {
                    (words, neg_a)
                };
                int::four_words::<TRUNCATE>(rt, ty, negative, words)
            }
        }
        BinOp::Mul => int::product4::<TRUNCATE>(rt, ty, neg_a != neg_b, a.as_array::<4>()?, b),
        BinOp::Mod => {
            let c = radix_complement4(b)?;
            let mut words = match *a {
                // Only the low word can differ when a >= 2^256 - c.
                [lo, hi, mid, top] if hi & mid & top == u64::MAX && lo >= c.wrapping_neg() => {
                    cold_path();
                    [lo.wrapping_add(c), 0, 0, 0]
                }
                _ if a.len() <= 4 => {
                    if TRUNCATE || neg_a == neg_b || a.is_empty() {
                        return Some(out.convert(rt, left));
                    }
                    let mut words = [0; 4];
                    words[..a.len()].copy_from_slice(a);
                    words
                }
                _ => remainder_mod4(a, c)?,
            };
            // A flooring residue takes the divisor's sign: `|b| - r` for operands of mixed sign.
            if !TRUNCATE && neg_a != neg_b && words != [0; 4] {
                sub_from(b, &mut words, 4);
            }
            int::four_words::<TRUNCATE>(rt, ty, if TRUNCATE { neg_a } else { neg_b }, words)
        }
        _ => return None,
    };
    // These are the GC roots of the borrowed limbs across result allocation.
    black_box((left, right));
    Some(result)
}

/// Scale inline digits without expanding the boxed scalar into another limb array.
fn scale_words<const JS: bool>(
    rt: &mut Rt, out: int::Output, other: Value, negative: bool, words: &[u64], scalar: i64,
) -> PyResult<Value> {
    match scalar {
        0 => return out.word(rt, 0),
        1 => return out.convert(rt, other),
        _ => {}
    }
    let negative = negative != (scalar < 0);
    let word = scalar.unsigned_abs();
    let ty = out.ty(rt);
    let result = if let Some(four) = words.as_array::<4>() {
        int::scaled_four_words::<JS>(rt, ty, negative, four, word)
    } else {
        int::from_fill::<JS>(rt, ty, negative, words.len() + 1, |dest| {
            int::magnitude::mul_word(words, word, dest)
        })
    };
    black_box(other); // owns the digits across allocation
    result
}

/// Mixed representation in the JS boxed multiply: one operand is already unpacked.
pub fn js_scale_magnitude(
    rt: &mut Rt, object: crate::Gc<int::BigInt>, scalar: i128,
) -> Option<PyResult<Value>> {
    let scalar = i64::try_from(scalar).ok()?;
    let out = int::Output::Js(object.ty());
    let value = object.value(rt);
    if let Some((negative, words)) = object.magnitude() {
        return Some(scale_words::<true>(rt, out, value, negative, words, scalar));
    }
    let wide = object.wide()?;
    // Already have both the borrowed wide payload and the native scalar. Don't box or
    // reclassify them through the general binary kernel.
    let product = match scalar {
        0 => out.word(rt, 0),
        1 => Ok(value),
        _ => out.big(rt, wide * scalar),
    };
    black_box(value);
    Some(product)
}

/// Exact `a ** 2n` for a guarded JS BigInt. The caller checks the JS power size
/// limit for external digits; every inline magnitude fits that limit when squared.
pub fn js_square(rt: &mut Rt, a: crate::Gc<int::BigInt>) -> PyResult<Value> {
    let ty = a.ty();
    let out = int::Output::Js(ty);
    let result = if let Some((_, words)) = a.magnitude() {
        int::js_square_words(rt, ty, words)
    } else if let Some(n) = a.inline() {
        let n = n.unsigned_abs();
        if let Ok(word) = u64::try_from(n) {
            let p = u128::from(word) * u128::from(word);
            if p <= i128::MAX as u128 { out.word(rt, p as i128) } else { out.high_unsigned(rt, p) }
        } else {
            int::js_square_words(rt, ty, &[n as u64, (n >> 64) as u64])
        }
    } else {
        let wide = a.wide().expect("wide integer");
        out.big(rt, Integer::from(int::magnitude::wide_square(wide.magnitude())))
    };
    black_box(a); // owns the borrowed magnitude across the result allocation
    result
}

/// The binary kernel for a pair already known to be heap integers.
///
/// When both digit arrays live in their objects, borrow them directly instead of probing
/// the word kernel and redispatching. Neither operand can be zero in this representation.
#[inline]
pub fn js_magnitude_arithmetic(
    rt: &mut Rt, op: BinOp, left: crate::Gc<int::BigInt>, right: crate::Gc<int::BigInt>,
) -> Option<PyResult<Value>> {
    if matches!(op, BinOp::And | BinOp::Or | BinOp::Xor) {
        return js_bitwise_magnitudes(rt, op, left, right);
    }
    if !matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::FloorDiv | BinOp::Mod) {
        return None;
    }
    let (neg_a, a) = left.magnitude()?;
    let (neg_b, b) = right.magnitude()?;
    let out = int::Output::Js(left.ty());
    let lhs = (left.value(rt), neg_a, a);
    let rhs = right.value(rt);
    if matches!(op, BinOp::Mul | BinOp::FloorDiv | BinOp::Mod)
        && (a.len() > int::MEDIUM_LIMBS || b.len() > int::MEDIUM_LIMBS)
    {
        return Some(large_inline_arithmetic::<true>(rt, out, op, lhs, (rhs, neg_b, b)));
    }
    if let Some(b4) = b.as_array::<4>()
        && let Some(result) = four_limb::<true>(rt, out, op, lhs, (rhs, neg_b, b4))
    {
        return Some(result);
    }
    Some(magnitude_arithmetic::<true>(rt, out, op, lhs, (rhs, neg_b, b)))
}

/// `&`, `|` or `^` of two non-negative inline magnitudes straight into the result's limbs, as
/// the exact Python kernels do it; `None` for a negative operand (two's complement).
fn js_bitwise_magnitudes(
    rt: &mut Rt, op: BinOp, left: crate::Gc<int::BigInt>, right: crate::Gc<int::BigInt>,
) -> Option<PyResult<Value>> {
    let (false, a) = left.magnitude()? else { return None };
    let (false, b) = right.magnitude()? else { return None };
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    let (m, n) = (b.len(), a.len());
    let out = int::Output::Js(left.ty());
    let result = match op {
        BinOp::And => {
            let mut len = m;
            while len > 0 && a[len - 1] & b[len - 1] == 0 {
                len -= 1;
            }
            out.fill(rt, false, len, |dest| {
                int::magnitude::and_words(dest, &a[..len], &b[..len]);
                len
            })
        }
        _ => out.fill(rt, false, n, |dest| {
            let (low, high) = dest.split_at_mut(m);
            if op == BinOp::Or {
                int::magnitude::or_words(low, &a[..m], b);
            } else {
                int::magnitude::xor_words(low, &a[..m], b);
            }
            int::magnitude::copy_words(high, &a[m..]);
            n
        }),
    };
    // The objects own the borrowed magnitudes across the result's allocation.
    black_box((left, right));
    Some(result)
}

/// Whether two observed integer operands fit the temporary product of [`js_product_remainder`].
pub fn inline_product_fits(left: Value, right: Value) -> bool {
    int::magnitude_bits(left).div_ceil(64) + int::magnitude_bits(right).div_ceil(64) <= int::MEDIUM_LIMBS as u64
}

/// Truncating `(left * right) % modulus` on inline magnitudes.
///
/// The product is temporary scratch, not a GC object. `None` retries the original
/// operations (including a zero divisor, a wide operand, or a product too long for the
/// inline division workspace). With `NORMALIZE`, require a positive modulus and replace a
/// negative residue by `m - |r|` before boxing. Callers that elide an allocation must
/// exclude observers.
pub fn js_product_remainder<const NORMALIZE: bool>(
    rt: &mut Rt, left: Value, right: Value, modulus: Value,
) -> Option<PyResult<Value>> {
    let object = int::js_object(left)?;
    let ty = object.ty();
    let (mut la, mut lb, mut lm) = ([0; 2], [0; 2], [0; 2]);
    let (na, a) = object.limbs(&mut la)?;
    let (nb, b) = if left == right { (na, a) } else { int::limbs(&right, &mut lb)? };
    let (negative_m, m) = int::limbs(&modulus, &mut lm)?;
    if NORMALIZE && negative_m {
        return None; // `r + m` for a negative m is not the Euclidean residue.
    }
    let negative = na != nb;
    if let (Some(a), Some(b)) = (a.as_array::<4>(), b.as_array::<4>())
        && let Some(c) = int::magnitude::radix_complement4(m)
    {
        let mut words = int::magnitude::product_mod4(a, b, c);
        if NORMALIZE && negative && words != [0; 4] {
            int::magnitude::sub_from(m, &mut words, 4);
        }
        let result = int::four_words::<true>(rt, ty, !NORMALIZE && negative, words);
        black_box((left, right, modulus));
        return Some(result);
    }
    if m.is_empty() || a.len() + b.len() > int::MEDIUM_LIMBS {
        return None;
    }
    if a.is_empty() || b.is_empty() {
        return Some(int::Output::Js(ty).word(rt, 0));
    }
    let mut words = [0; int::MEDIUM_LIMBS];
    int::magnitude::mul(a, b, &mut words);
    let capacity = a.len() + b.len();
    let n = capacity - usize::from(words[capacity - 1] == 0);
    let product = &words[..n];
    let neg = !NORMALIZE && negative;
    let result = match int::magnitude::order(product, m) {
        Ordering::Less if NORMALIZE && negative => int::from_fill::<true>(rt, ty, false, m.len(), |dest| {
            int::magnitude::sub(m, product, dest)
        }),
        Ordering::Less => int::Output::Js(ty).fill(rt, neg, n, |dest| {
            dest.copy_from_slice(product);
            n
        }),
        Ordering::Equal => int::Output::Js(ty).word(rt, 0),
        Ordering::Greater => int::from_fill::<true>(rt, ty, neg, m.len(), |dest| {
            let n = int::magnitude::remainder(product, m, dest);
            if NORMALIZE && negative && dest[..n].iter().any(|&word| word != 0) {
                int::magnitude::sub_from(m, dest, n)
            } else {
                n
            }
        }),
    };
    black_box((left, right, modulus));
    Some(result)
}

/// Python's flooring `(left * right) % modulus` on exact heap ints of four limbs by a
/// modulus `±(2^256 - c)`, without allocating the product. `None` for any other operands.
pub fn product_remainder(
    rt: &mut Rt,
    left: Value,
    right: Value,
    modulus: Value,
) -> Option<PyResult<Value>> {
    if !(left.is_bigint() && right.is_bigint() && modulus.is_bigint()) {
        return None;
    }
    let (mut la, mut lb, mut lm) = ([0; 2], [0; 2], [0; 2]);
    let (na, a) = int::limbs(&left, &mut la)?;
    let (nb, b) = if left == right {
        (na, a)
    } else {
        int::limbs(&right, &mut lb)?
    };
    let (negative_m, m) = int::limbs(&modulus, &mut lm)?;
    let (a, b, c) = (
        a.as_array::<4>()?,
        b.as_array::<4>()?,
        int::magnitude::radix_complement4(m)?,
    );
    let mut words = int::magnitude::product_mod4(a, b, c);
    // The flooring residue takes the modulus's sign: `|m| - r` when the product's differs.
    if (na != nb) != negative_m && words != [0; 4] {
        int::magnitude::sub_from(m, &mut words, 4);
    }
    let ty = int::Output::Python.ty(rt);
    let result = int::four_words::<false>(rt, ty, negative_m, words);
    black_box((left, right, modulus)); // own the borrowed limbs across the allocation
    Some(result)
}

/// `*`, `//`, `%` and `** 2` on inline magnitudes beyond [`int::MEDIUM_LIMBS`] (17..=1022
/// limbs): runs x2's 64-bit multiplication and division kernels directly on the borrowed
/// limbs, without round-tripping operands through `num_bigint`.
#[inline(never)]
fn large_inline_arithmetic<const TRUNCATE: bool>(
    rt: &mut Rt,
    out: int::Output,
    op: BinOp,
    (left, neg_a, a): (Value, bool, &[u64]),
    (right, neg_b, b): (Value, bool, &[u64]),
) -> PyResult<Value> {
    let ty = out.ty(rt);
    let result = match op {
        BinOp::Mul => {
            if a.is_empty() || b.is_empty() {
                out.word(rt, 0)
            } else {
                let square = left == right;
                let negative = !square && (neg_a != neg_b);
                int::product_limbs::<TRUNCATE>(rt, ty, negative, a, b, square)
            }
        }
        BinOp::FloorDiv | BinOp::Mod if b.is_empty() => {
            Err(rt.raise(Exc::ZeroDivisionError, "division by zero"))
        }
        BinOp::FloorDiv => {
            let negative = neg_a != neg_b;
            if int::magnitude::order(a, b).is_lt() {
                out.word(rt, -i128::from(!TRUNCATE && negative && !a.is_empty()))
            } else {
                let q = int::magnitude::quotient_limbs(a, b, !TRUNCATE && negative);
                int::from_limbs::<TRUNCATE>(rt, ty, negative, &q)
            }
        }
        BinOp::Mod => match int::magnitude::order(a, b) {
            Ordering::Less if TRUNCATE || neg_a == neg_b || a.is_empty() => {
                out.convert(rt, left)
            }
            Ordering::Less => int::from_fill::<TRUNCATE>(rt, ty, neg_b, b.len(), |dest| {
                int::magnitude::sub(b, a, dest)
            }),
            Ordering::Equal => out.word(rt, 0),
            Ordering::Greater => {
                let (_, r) = int::magnitude::divide_limbs(a, b);
                if r.is_empty() {
                    out.word(rt, 0)
                } else if !TRUNCATE && neg_a != neg_b {
                    int::from_fill::<TRUNCATE>(rt, ty, neg_b, b.len(), |dest| {
                        int::magnitude::sub(b, &r, dest)
                    })
                } else {
                    let negative = if TRUNCATE { neg_a } else { neg_b };
                    int::from_limbs::<TRUNCATE>(rt, ty, negative, &r)
                }
            }
        },
        _ => unreachable!("large inline magnitude operator"),
    };
    // These are the GC roots of the borrowed limbs across result allocation.
    black_box((left, right));
    result
}

fn magnitude_arithmetic<const TRUNCATE: bool>(
    rt: &mut Rt, out: int::Output, op: BinOp, (left, neg_a, a): (Value, bool, &[u64]),
    (right, neg_b, b): (Value, bool, &[u64]),
) -> PyResult<Value> {
    use int::magnitude::{mul, order, quotient, remainder, sub, sub_from};

    let ty = out.ty(rt);
    let result = match op {
        BinOp::Add | BinOp::Sub => sum_words::<TRUNCATE>(rt, ty, neg_a, a, neg_b ^ (op == BinOp::Sub), b),
        BinOp::Mul => {
            let negative = neg_a != neg_b;
            let capacity = a.len() + b.len();
            // For normalized nonzero factors at most the top product limb can vanish.
            // Thus from four limbs of capacity up the result cannot fold back to i128.
            if !a.is_empty() && !b.is_empty() && (4..=int::MEDIUM_LIMBS).contains(&capacity) {
                int::inline_product(rt, ty, negative, a, b)
            } else {
                int::from_fill::<TRUNCATE>(rt, ty, negative, capacity, |dest| {
                    if a.len() > 8 && left == right {
                        int::magnitude::square(a, dest)
                    } else {
                        mul(a, b, dest)
                    }
                })
            }
        }
        BinOp::FloorDiv | BinOp::Mod if b.is_empty() => {
            return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
        }
        BinOp::FloorDiv => {
            let negative = neg_a != neg_b;
            if order(a, b).is_lt() {
                return out.word(rt, -i128::from(!TRUNCATE && negative && !a.is_empty()));
            }
            let qlen = a.len() - b.len() + 1;
            let capacity = qlen + usize::from(!TRUNCATE && negative);
            int::from_fill::<TRUNCATE>(rt, ty, negative, capacity, |dest| {
                if quotient(a, b, &mut dest[..qlen]) && !TRUNCATE && negative {
                    let mut carry = true;
                    for digit in &mut dest[..qlen] {
                        (*digit, carry) = digit.overflowing_add(1);
                        if !carry {
                            break;
                        }
                    }
                    if carry {
                        dest[qlen] = 1;
                        return qlen + 1;
                    }
                }
                qlen
            })
        }
        BinOp::Mod => match order(a, b) {
            Ordering::Less if TRUNCATE || neg_a == neg_b || a.is_empty() => out.convert(rt, left),
            Ordering::Less => int::from_fill::<TRUNCATE>(rt, ty, neg_b, b.len(), |dest| sub(b, a, dest)),
            Ordering::Equal => out.word(rt, 0),
            Ordering::Greater => {
                let negative = if TRUNCATE { neg_a } else { neg_b };
                int::from_fill::<TRUNCATE>(rt, ty, negative, b.len(), |dest| {
                    let len = remainder(a, b, dest);
                    if !TRUNCATE && neg_a != neg_b && dest[..len].iter().any(|&digit| digit != 0) {
                        sub_from(b, dest, len)
                    } else {
                        len
                    }
                })
            }
        },
        _ => unreachable!("inline magnitude arithmetic operator"),
    };
    // These are the GC roots of the borrowed limbs across result allocation.
    black_box((left, right));
    result
}

/// Signed magnitude sum; the four-limb caller specializes the carry loops and
/// allocation sizes without changing how cancellation packs into i128.
#[inline(always)]
fn sum_words<const JS: bool>(
    rt: &mut Rt, ty: crate::Gc<crate::Type>, neg_a: bool, a: &[u64], neg_b: bool, b: &[u64],
) -> PyResult<Value> {
    use int::magnitude::{add, add_capacity, order, sub};
    if neg_a == neg_b {
        let cap = add_capacity(a, b);
        let max_len = a.len().max(b.len());
        if cap == max_len && (3..=int::INLINE_LIMBS).contains(&max_len) {
            let (boxed, dest) = int::alloc_exact_magnitude::<JS>(rt, ty, neg_a, max_len)?;
            let len = add(a, b, dest);
            debug_assert_eq!(len, max_len);
            return Ok(boxed);
        }
        int::from_fill::<JS>(rt, ty, neg_a, cap, |dest| add(a, b, dest))
    } else {
        let (big, small, neg) = if order(a, b).is_lt() { (b, a, neg_b) } else { (a, b, neg_a) };
        int::from_fill::<JS>(rt, ty, neg, big.len(), |dest| sub(big, small, dest))
    }
}

/// `&`, `|` or `^` of exact ints whose digits are inline, specialized on `OP` at compile
/// time; `None` for wide operands.
#[inline(always)]
fn medium_bitwise_op<const TRUNCATE: bool, const OP: u8>(
    rt: &mut Rt, out: int::Output, left: Value, right: Value,
) -> Option<PyResult<Value>> {
    let (mut low_a, mut low_b) = ([0; 2], [0; 2]);
    let (neg_a, a) = int::limbs(&left, &mut low_a)?;
    let (neg_b, b) = int::limbs(&right, &mut low_b)?;
    let result = medium_bitwise_limbs::<TRUNCATE, OP>(rt, out, left, (neg_a, a), right, (neg_b, b));
    // `a` and `b` may borrow the operands' payloads, which only these values keep alive.
    black_box((left, right));
    Some(result)
}

/// Bitwise kernel on unpacked inline magnitudes with exact-length pre-scans before
/// allocation so sparse results skip oversized heap objects and trailing-zero trim loops.
#[inline(always)]
fn medium_bitwise_limbs<const TRUNCATE: bool, const OP: u8>(
    rt: &mut Rt,
    out: int::Output,
    left: Value,
    (neg_a, a): (bool, &[u64]),
    right: Value,
    (neg_b, b): (bool, &[u64]),
) -> PyResult<Value> {
    use int::magnitude::{
        add_one, add_one_capacity, bitwise_and_neg_neg, bitwise_or_neg_neg, bitwise_or_pos_neg_n,
        bitwise_xor_neg_neg, bitwise_xor_pos_neg, copy_words, sub_one,
    };

    match const { bitwise_from_u8(OP) } {
        Bitwise::And => {
            if left == right {
                return out.convert(rt, left);
            }
            match (neg_a, neg_b) {
                (false, false) => {
                    let mut n = a.len().min(b.len());
                    while n > 0 && (a[n - 1] & b[n - 1]) == 0 {
                        n -= 1;
                    }
                    match n {
                        0 => out.word(rt, 0),
                        1 => out.word(rt, i128::from(a[0] & b[0])),
                        2 => int::from_two_unsigned::<TRUNCATE>(rt, out, false, a[0] & b[0], a[1] & b[1]),
                        _ => {
                            let (boxed, dest) = int::alloc_exact_magnitude::<TRUNCATE>(rt, out.ty(rt), false, n)?;
                            let (a, b) = (&a[..n], &b[..n]);
                            for i in 0..n {
                                dest[i] = a[i] & b[i];
                            }
                            Ok(boxed)
                        }
                    }
                }
                (false, true) | (true, false) => {
                    let (pos_val, a, b) = if !neg_a { (left, a, b) } else { (right, b, a) };
                    if a.is_empty() {
                        return out.word(rt, 0);
                    }
                    if b == [1] {
                        return out.convert(rt, pos_val);
                    }
                    let k = if b[0] != 0 {
                        0
                    } else {
                        b.iter().position(|&w| w != 0).expect("nonzero negative")
                    };
                    let mut n = a.len();
                    if k >= n {
                        return out.word(rt, 0);
                    }
                    if n <= b.len() {
                        while n > k + 1 && (a[n - 1] & !b[n - 1]) == 0 {
                            n -= 1;
                        }
                        if n == k + 1 && (a[k] & !(b[k] - 1)) == 0 {
                            return out.word(rt, 0);
                        }
                    }
                    match n {
                        1 => out.word(rt, i128::from(a[0] & !(b[0] - 1))),
                        2 => {
                            let lo = if k == 0 { a[0] & !(b[0] - 1) } else { 0 };
                            let hi = if b.len() == 1 {
                                a[1]
                            } else if k == 0 {
                                a[1] & !b[1]
                            } else {
                                a[1] & !(b[1] - 1)
                            };
                            int::from_two_unsigned::<TRUNCATE>(rt, out, false, lo, hi)
                        }
                        _ => {
                            let (boxed, dest) = int::alloc_exact_magnitude::<TRUNCATE>(rt, out.ty(rt), false, n)?;
                            if k > 0 {
                                dest[..k].fill(0);
                            }
                            dest[k] = a[k] & !(b[k] - 1);
                            let m = b.len().min(n);
                            for i in k + 1..m {
                                dest[i] = a[i] & !b[i];
                            }
                            if n > m {
                                copy_words(&mut dest[m..n], &a[m..n]);
                            }
                            Ok(boxed)
                        }
                    }
                }
                (true, true) => {
                    if a == [1] {
                        return out.convert(rt, right);
                    }
                    if b == [1] {
                        return out.convert(rt, left);
                    }
                    let capacity = a.len().max(b.len()) + 1;
                    int::from_fill::<TRUNCATE>(rt, out.ty(rt), true, capacity, |dest| {
                        bitwise_and_neg_neg(a, b, dest)
                    })
                }
            }
        }
        Bitwise::Or => {
            if left == right || b.is_empty() {
                return out.convert(rt, left);
            }
            if a.is_empty() {
                return out.convert(rt, right);
            }
            match (neg_a, neg_b) {
                (false, false) => {
                    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
                    let (m, n) = (b.len(), a.len());
                    if n >= 3 {
                        let (boxed, dest) = int::alloc_exact_magnitude::<TRUNCATE>(rt, out.ty(rt), false, n)?;
                        let (dest_lo, dest_hi) = dest.split_at_mut(m);
                        let (a_lo, a_hi) = a.split_at(m);
                        for i in 0..m {
                            dest_lo[i] = a_lo[i] | b[i];
                        }
                        copy_words(dest_hi, a_hi);
                        Ok(boxed)
                    } else {
                        let lo = a[0] | b[0];
                        let hi = a.get(1).copied().unwrap_or(0) | b.get(1).copied().unwrap_or(0);
                        if hi == 0 {
                            out.word(rt, i128::from(lo))
                        } else {
                            int::from_two_unsigned::<TRUNCATE>(rt, out, false, lo, hi)
                        }
                    }
                }
                (false, true) | (true, false) => {
                    let (a, b) = if !neg_a { (a, b) } else { (b, a) };
                    if b == [1] {
                        return out.word(rt, -1);
                    }
                    let k = if b[0] != 0 {
                        0
                    } else {
                        b.iter().position(|&w| w != 0).expect("nonzero negative")
                    };
                    let mut n = b.len();
                    while n > k + 1 && (b[n - 1] & !a.get(n - 1).copied().unwrap_or(0)) == 0 {
                        n -= 1;
                    }
                    if n >= 3 && n > k + 1 {
                        let (boxed, dest) = int::alloc_exact_magnitude::<TRUNCATE>(rt, out.ty(rt), true, n)?;
                        bitwise_or_pos_neg_n(a, b, k, n, dest);
                        Ok(boxed)
                    } else {
                        int::from_fill::<TRUNCATE>(rt, out.ty(rt), true, n, |dest| {
                            bitwise_or_pos_neg_n(a, b, k, n, dest)
                        })
                    }
                }
                (true, true) => {
                    if a == [1] || b == [1] {
                        return out.word(rt, -1);
                    }
                    let capacity = a.len().min(b.len());
                    int::from_fill::<TRUNCATE>(rt, out.ty(rt), true, capacity, |dest| {
                        bitwise_or_neg_neg(a, b, dest)
                    })
                }
            }
        }
        Bitwise::Xor => {
            if left == right {
                return out.word(rt, 0);
            }
            if b.is_empty() {
                return out.convert(rt, left);
            }
            if a.is_empty() {
                return out.convert(rt, right);
            }
            match (neg_a, neg_b) {
                (false, false) => {
                    if a.len() == b.len() {
                        let mut n = a.len();
                        while n > 0 && (a[n - 1] ^ b[n - 1]) == 0 {
                            n -= 1;
                        }
                        match n {
                            0 => out.word(rt, 0),
                            1 => out.word(rt, i128::from(a[0] ^ b[0])),
                            2 => int::from_two_unsigned::<TRUNCATE>(rt, out, false, a[0] ^ b[0], a[1] ^ b[1]),
                            _ => {
                                let (boxed, dest) = int::alloc_exact_magnitude::<TRUNCATE>(rt, out.ty(rt), false, n)?;
                                let (a, b) = (&a[..n], &b[..n]);
                                for i in 0..n {
                                    dest[i] = a[i] ^ b[i];
                                }
                                Ok(boxed)
                            }
                        }
                    } else {
                        let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
                        let (m, n) = (b.len(), a.len());
                        if n >= 3 {
                            let (boxed, dest) = int::alloc_exact_magnitude::<TRUNCATE>(rt, out.ty(rt), false, n)?;
                            let (dest_lo, dest_hi) = dest.split_at_mut(m);
                            let (a_lo, a_hi) = a.split_at(m);
                            for i in 0..m {
                                dest_lo[i] = a_lo[i] ^ b[i];
                            }
                            copy_words(dest_hi, a_hi);
                            Ok(boxed)
                        } else {
                            let lo = a[0] ^ b[0];
                            let hi = a[1];
                            int::from_two_unsigned::<TRUNCATE>(rt, out, false, lo, hi)
                        }
                    }
                }
                (false, true) | (true, false) => {
                    let (a, b) = if !neg_a { (a, b) } else { (b, a) };
                    if b == [1] {
                        let cap = add_one_capacity(a);
                        if cap == a.len() && (3..=int::INLINE_LIMBS).contains(&cap) {
                            let (boxed, dest) = int::alloc_exact_magnitude::<TRUNCATE>(rt, out.ty(rt), true, cap)?;
                            let len = add_one(a, dest);
                            debug_assert_eq!(len, cap);
                            return Ok(boxed);
                        }
                        return int::from_fill::<TRUNCATE>(rt, out.ty(rt), true, cap, |dest| add_one(a, dest));
                    }
                    let capacity = a.len().max(b.len()) + 1;
                    int::from_fill::<TRUNCATE>(rt, out.ty(rt), true, capacity, |dest| {
                        bitwise_xor_pos_neg(a, b, dest)
                    })
                }
                (true, true) => {
                    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
                    if b == [1] && a.len() >= 3 && (a[0] != 0 || a[a.len() - 1] > 1) {
                        let (boxed, dest) = int::alloc_exact_magnitude::<TRUNCATE>(rt, out.ty(rt), false, a.len())?;
                        sub_one(a, dest);
                        return Ok(boxed);
                    }
                    let capacity = a.len();
                    int::from_fill::<TRUNCATE>(rt, out.ty(rt), false, capacity, |dest| {
                        bitwise_xor_neg_neg(a, b, dest)
                    })
                }
            }
        }
    }
}

/// `left << count` (`LEFT_SHIFT`) or the flooring `left >> count` of an exact int whose
/// digits are inline, by an immediate nonnegative `count`; `None` for any other count, a wide
/// operand, or a result wider than the inline scratch (the general path decides those).
#[inline(always)]
fn medium_shift<const TRUNCATE: bool, const LEFT_SHIFT: bool>(
    rt: &mut Rt, out: int::Output, left: Value, count: Value,
) -> Option<PyResult<Value>> {
    let count = usize::try_from(count.is_int_or_bool().then(|| count.as_int())?).ok()?;
    let mut low = [0; 2];
    let (negative, a) = int::limbs(&left, &mut low)?;
    let Some(&top) = a.last() else {
        return Some(out.word(rt, 0));
    };
    if count == 0 {
        return Some(out.convert(rt, left));
    }
    let result = if LEFT_SHIFT {
        let bits = (count % 64) as u32;
        let top_carry = usize::from(bits != 0 && top >> (64 - bits) != 0);
        let capacity = a
            .len()
            .checked_add(count / 64 + top_carry)
            .filter(|&n| n <= int::INLINE_LIMBS)?;
        if (3..=int::INLINE_LIMBS).contains(&capacity) {
            match int::alloc_exact_magnitude::<TRUNCATE>(rt, out.ty(rt), negative, capacity) {
                Ok((boxed, dest)) => {
                    let len = int::magnitude::shift_left(a, count, dest);
                    debug_assert_eq!(len, capacity);
                    Ok(boxed)
                }
                Err(e) => Err(e),
            }
        } else {
            int::from_fill::<TRUNCATE>(rt, out.ty(rt), negative, capacity, |dest| {
                int::magnitude::shift_left(a, count, dest)
            })
        }
    } else {
        if count >= 64 * (a.len() - 1) + top.bit_width() as usize {
            return Some(out.word(rt, -i128::from(negative)));
        }
        // Flooring a negative quotient adds one to its magnitude when a set bit was lost.
        let rlen = a.len() - count / 64;
        int::from_fill::<TRUNCATE>(
            rt,
            out.ty(rt),
            negative,
            rlen + usize::from(negative),
            |dest| {
                let (len, lost) = int::magnitude::shift_right(a, count, dest);
                if !(negative && lost) {
                    return len;
                }
                let mut carry = true;
                for digit in &mut dest[..len] {
                    (*digit, carry) = digit.overflowing_add(1);
                    if !carry {
                        break;
                    }
                }
                if carry {
                    dest[len] = 1;
                    len + 1
                } else {
                    len
                }
            },
        )
    };
    // `a` may borrow the operand's payload, which only `left` keeps alive.
    black_box(left);
    Some(result)
}

/// `x op y` for `i128` operands when machine words compute it exactly; `None` sends
/// overflow, true division, powers and every error case to the arbitrary-precision path.
#[inline(always)]
pub fn small_binary(rt: &mut Rt, op: BinOp, x: i128, y: i128) -> Option<PyResult<Value>> {
    small_op::<false>(rt, int::Output::Python, op, x, y)
}

/// `x op y` on the `i128` payloads of two JS `BigInt`s of type `ty`, division truncating.
///
/// The interpreter's `BigInt` operator path runs it ahead of the boxed kernels; `None` exactly
/// when [`truncating_integer_op`] would take its arbitrary-precision path.
#[inline(always)]
pub fn js_small_op(rt: &mut Rt, ty: crate::Gc<crate::Type>, op: BinOp, x: i128, y: i128) -> Option<PyResult<Value>> {
    small_op::<true>(rt, int::Output::Js(ty), op, x, y)
}

#[inline(always)]
fn small_op<const TRUNCATE: bool>(rt: &mut Rt, out: int::Output, op: BinOp, x: i128, y: i128) -> Option<PyResult<Value>> {
    let value = match op {
        BinOp::Add => x.checked_add(y)?,
        BinOp::Sub => x.checked_sub(y)?,
        BinOp::Mul => {
            if let (Ok(a), Ok(b)) = (u64::try_from(x), u64::try_from(y)) {
                let product = u128::from(a) * u128::from(b);
                if product > i128::MAX as u128 {
                    return Some(out.high_unsigned(rt, product));
                }
                product as i128
            } else if let (Ok(a), Ok(b)) = (i64::try_from(x), i64::try_from(y)) {
                i128::from(a) * i128::from(b)
            } else {
                x.checked_mul(y)?
            }
        }
        BinOp::And => x & y,
        BinOp::Or => x | y,
        BinOp::Xor => x ^ y,
        BinOp::LShift if (0..128).contains(&y) => {
            let shifted = x << y as u32;
            if shifted >> y as u32 != x {
                return None;
            }
            shifted
        }
        BinOp::RShift if y >= 0 => x >> y.min(127) as u32,
        BinOp::FloorDiv | BinOp::Mod | BinOp::DivMod
            if y > 0 && (y as u128).is_power_of_two() && (!TRUNCATE || x >= 0) =>
        {
            // Arithmetic right shift already floors a negative dividend.
            let q = x >> y.trailing_zeros();
            let r = x & (y - 1);
            match op {
                BinOp::FloorDiv => q,
                BinOp::Mod => r,
                _ => return Some(small_pair(rt, q, r)),
            }
        }
        BinOp::FloorDiv | BinOp::Mod | BinOp::DivMod if y != 0 && (x != i128::MIN || y != -1) => {
            let (mut q, mut r) = if let (Ok(a), Ok(b)) = (i64::try_from(x), i64::try_from(y))
                && (a != i64::MIN || b != -1)
            {
                (i128::from(a / b), i128::from(a % b))
            } else {
                (x / y, x % y)
            };
            if !TRUNCATE && r != 0 && (r < 0) != (y < 0) {
                q -= 1;
                r += y;
            }
            match op {
                BinOp::FloorDiv => q,
                BinOp::Mod => r,
                _ => return Some(small_pair(rt, q, r)),
            }
        }
        _ => return None,
    };
    Some(out.word(rt, value))
}

fn integer_binary(
    rt: &mut Rt,
    out: int::Output,
    op: BinOp,
    left: Value,
    x: &Integer,
    y: &Integer,
    truncate: bool,
) -> PyResult<Value> {
    match op {
        BinOp::Add => out.big(rt, x + y),
        BinOp::Sub => out.big(rt, x - y),
        BinOp::Mul => out.big(rt, int::multiply(x, y)),
        BinOp::And => out.big(rt, x & y),
        BinOp::Or => out.big(rt, x | y),
        BinOp::Xor => out.big(rt, x ^ y),
        BinOp::TrueDiv => int::ratio_to_f64(rt, x, y).map(Value::from_f64),
        BinOp::FloorDiv | BinOp::Mod | BinOp::DivMod => {
            if y.sign() == Sign::NoSign {
                return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
            }
            match op {
                BinOp::FloorDiv => {
                    if let Some(q) = short_quotient(x, y, truncate) {
                        out.word(rt, q)
                    } else {
                        let sign = x.sign() * y.sign();
                        let q = int::magnitude::wide_quotient(x.magnitude(), y.magnitude(), !truncate && sign == Sign::Minus);
                        out.big(rt, Integer::from_biguint(sign, q))
                    }
                }
                BinOp::Mod => {
                    if x.bits() <= y.bits() {
                        match x.magnitude().cmp(y.magnitude()) {
                            Ordering::Less if truncate || x.sign() == y.sign() || x.sign() == Sign::NoSign => {
                                return out.convert(rt, left);
                            }
                            Ordering::Less => return out.big(rt, x + y),
                            Ordering::Equal => return out.word(rt, 0),
                            // Equal bit lengths imply |x| < 2*|y|.
                            Ordering::Greater => {
                                let r = x.magnitude() - y.magnitude();
                                return out.big(rt, signed_remainder(x, y, r, truncate));
                            }
                        }
                    }
                    out.big(rt, modulo(x, y, truncate))
                }
                _ => {
                    if x.magnitude() < y.magnitude() {
                        // CPython's `long_divrem` shortcut: the quotient is 0 and the
                        // remainder `x` itself, or -1 and `x + y` when the signs differ.
                        let (q, r) = if x.sign() == y.sign() || x.sign() == Sign::NoSign {
                            (out.word(rt, 0)?, out.convert(rt, left)?)
                        } else {
                            (out.word(rt, -1)?, out.big(rt, x + y)?)
                        };
                        return tuple::from_slice(rt, &[q, r]);
                    }
                    let (q, r) = floor_divmod(x, y);
                    let q = out.big(rt, q)?;
                    let r = out.big(rt, r)?;
                    tuple::from_slice(rt, &[q, r])
                }
            }
        }
        BinOp::LShift | BinOp::RShift => {
            if y.sign() == Sign::Minus {
                return Err(rt.raise(Exc::ValueError, "negative shift count"));
            }
            if x.sign() == Sign::NoSign {
                return out.word(rt, 0);
            }
            if op == BinOp::RShift
                && (y.bits() > 63
                    || int::integer_i64(y).is_none_or(|count| count as u64 >= x.bits()))
            {
                return out.word(rt, if x.sign() == Sign::Minus { -1 } else { 0 });
            }
            let Some(count) = int::integer_i64(y) else {
                return Err(rt.raise(Exc::OverflowError, "too many digits in integer"));
            };
            if op == BinOp::LShift {
                if (count as u64)
                    .checked_add(x.bits())
                    .is_none_or(|bits| bits > isize::MAX as u64)
                {
                    return Err(rt.raise(Exc::OverflowError, "too many digits in integer"));
                }
                // Reject impossible system allocations before entering the bigint allocator.
                let bytes = (count as u64 + x.bits()).div_ceil(8);
                if bytes > usize::MAX as u64 / 2 {
                    return Err(rt.raise(Exc::MemoryError, ""));
                }
                out.big(rt, x << count as usize)
            } else {
                out.big(rt, x >> count as usize)
            }
        }
        BinOp::Pow => power_integer(rt, out, x, y),
        BinOp::MatMul => unreachable!("handled before bigint conversion"),
    }
}

/// The `divmod` tuple of two `i128` results.
fn small_pair(rt: &mut Rt, q: i128, r: i128) -> PyResult<Value> {
    let q = int::from_i128(rt, q)?;
    let r = int::from_i128(rt, r)?;
    tuple::from_slice(rt, &[q, r])
}

/// Dispatches unary operators on exact numbers.
pub fn unary(rt: &mut Rt, op: UnaryOp, a: Value) -> PyResult<Value> {
    unary_as(rt, int::Output::Python, op, a)
}

/// Unary integer operations with the result stored directly in its frontend representation.
pub fn unary_as(rt: &mut Rt, out: int::Output, op: UnaryOp, a: Value) -> PyResult<Value> {
    if a.is_float() {
        let value = a.as_f64();
        return match op {
            UnaryOp::Neg => Ok(Value::from_f64(-value)),
            UnaryOp::Pos => Ok(a),
            UnaryOp::Abs => Ok(Value::from_f64(value.abs())),
            UnaryOp::Invert => {
                Err(rt.raise(Exc::TypeError, "bad operand type for unary ~: 'float'"))
            }
        };
    }
    if a.is_int_or_bool() {
        if op == UnaryOp::Invert && a.is_bool() {
            warnings::bool_invert(rt)?;
        }
        let result = match op {
            UnaryOp::Neg => a.int_neg(),
            UnaryOp::Pos => Value::int(a.as_int()),
            UnaryOp::Abs if a.as_int() < 0 => a.int_neg(),
            UnaryOp::Abs => Value::int(a.as_int()),
            UnaryOp::Invert => Value::int(!a.as_int()),
        };
        if let Some(result) = result {
            return out.convert(rt, result);
        }
    }
    if op == UnaryOp::Pos {
        return out.convert(rt, a);
    }
    if let Some(x) = int::operand_small(a) {
        let value = match op {
            UnaryOp::Neg | UnaryOp::Abs if x == i128::MIN => None,
            UnaryOp::Neg => Some(-x),
            UnaryOp::Abs if x >= 0 => return out.convert(rt, a),
            UnaryOp::Abs => Some(-x),
            UnaryOp::Invert => Some(!x),
            UnaryOp::Pos => unreachable!("handled above"),
        };
        if let Some(value) = value {
            return out.word(rt, value);
        }
    }
    let mut low = [0; 2];
    if let Some((negative, words)) = int::limbs(&a, &mut low) {
        let result = match op {
            UnaryOp::Neg => out.fill(rt, !negative, words.len(), |dest| {
                dest[..words.len()].copy_from_slice(words);
                words.len()
            }),
            UnaryOp::Abs if negative => out.fill(rt, false, words.len(), |dest| {
                dest[..words.len()].copy_from_slice(words);
                words.len()
            }),
            UnaryOp::Abs => out.convert(rt, a),
            UnaryOp::Invert => {
                if negative {
                    out.fill(rt, false, words.len(), |dest| int::magnitude::sub_one(words, dest))
                } else {
                    let capacity = int::magnitude::add_one_capacity(words);
                    out.fill(rt, true, capacity, |dest| int::magnitude::add_one(words, dest))
                }
            }
            UnaryOp::Pos => unreachable!("handled above"),
        };
        black_box(a);
        return result;
    }
    int::with_big(a, |x| match op {
        UnaryOp::Neg => out.big(rt, -x),
        UnaryOp::Abs if x.sign() == Sign::Minus => out.big(rt, -x),
        UnaryOp::Abs => out.convert(rt, a),
        UnaryOp::Invert => out.big(rt, !x),
        UnaryOp::Pos => unreachable!("handled above"),
    })
}

/// Three-argument power, including negative-exponent modular inversion.
pub fn pow_mod(rt: &mut Rt, a: Value, b: Value, m: Value) -> PyResult<Value> {
    if a.is_float() || b.is_float() || m.is_float() {
        return Err(rt.raise(
            Exc::TypeError,
            "pow() 3rd argument not allowed unless all arguments are integers",
        ));
    }
    int::with_big(a, |base| {
        int::with_big(b, |exponent| {
            int::with_big(m, |modulus| {
                if modulus.sign() == Sign::NoSign {
                    return Err(rt.raise(Exc::ValueError, "pow() 3rd argument cannot be 0"));
                }
                if modulus.magnitude().bits() == 1 {
                    return int::from_i64(rt, 0);
                }
                let result = if exponent.sign() == Sign::Minus {
                    let positive_modulus = Integer::from(modulus.magnitude().clone());
                    let inverse = inverse(rt, base, &positive_modulus)?;
                    let mut result = inverse.modpow(&-exponent, &positive_modulus);
                    if modulus.sign() == Sign::Minus && result.sign() != Sign::NoSign {
                        result -= positive_modulus;
                    }
                    result
                } else {
                    base.modpow(exponent, modulus)
                };
                int::from_big(rt, result)
            })
        })
    })
}

fn inverse(rt: &mut Rt, value: &Integer, modulus: &Integer) -> PyResult<Integer> {
    let mut old_r = modulus.clone();
    let mut r = modulo(value, modulus, false);
    let mut old_t = Integer::from(0);
    let mut t = Integer::from(1);
    while r.sign() != Sign::NoSign {
        let (q, next_r) = old_r.div_rem(&r);
        old_r = r;
        r = next_r;
        let next_t = old_t - q * &t;
        old_t = t;
        t = next_t;
    }
    if old_r != Integer::from(1) {
        return Err(rt.raise(
            Exc::ValueError,
            "base is not invertible for the given modulus",
        ));
    }
    Ok(modulo(&old_t, modulus, false))
}

fn power_integer(rt: &mut Rt, out: int::Output, base: &Integer, exponent: &Integer) -> PyResult<Value> {
    if exponent.sign() == Sign::Minus {
        let b = int::big_to_f64(rt, base)?;
        let e = int::big_to_f64(rt, exponent)?;
        return float::binary(rt, BinOp::Pow, b, e);
    }
    if exponent.sign() == Sign::NoSign {
        return out.word(rt, 1);
    }
    if base.sign() == Sign::NoSign {
        return out.word(rt, 0);
    }
    if base.magnitude().bits() == 1 {
        return out.word(
            rt,
            if base.sign() == Sign::Minus && exponent.bit(0) {
                -1
            } else {
                1
            },
        );
    }
    let Some(power) = int::integer_i64(exponent) else {
        return Err(rt.raise(Exc::OverflowError, "too many digits in integer"));
    };
    if let Ok(word) = i64::try_from(base) {
        return word_power(rt, out, word, power as u64);
    }
    // All intermediate digits stay in limb buffers, not in Python heap objects.
    let sign = if base.sign() == Sign::Minus && power & 1 == 1 { Sign::Minus } else { Sign::Plus };
    out.big(rt, Integer::from_biguint(sign, int::magnitude::power(base.magnitude(), power as u64)))
}

/// Square from the high exponent bit down so every non-square multiply uses the
/// original machine-word base, not a second growing bigint.
fn word_power(rt: &mut Rt, out: int::Output, base: i64, exponent: u64) -> PyResult<Value> {
    if exponent == 0 {
        return out.word(rt, 1);
    }
    let word = base.unsigned_abs();
    let sign = if base < 0 && !exponent.is_multiple_of(2) { Sign::Minus } else { Sign::Plus };
    if word.is_power_of_two()
        && let Some(shift) = u64::from(word.trailing_zeros()).checked_mul(exponent)
        && let Ok(shift) = usize::try_from(shift)
        && isize::try_from(shift).is_ok()
    {
        return out.big(rt, Integer::from_biguint(sign, BigUint::ONE << shift));
    }
    let magnitude = if word > 1 {
        int::magnitude::word_power(word, exponent)
    } else {
        BigUint::from(word)
    };
    out.big(rt, Integer::from_biguint(sign, magnitude))
}

/// Floor quotient when the magnitude quotient fits a word and its leading digits settle
/// the comparison. Neither operand is copied, even when their low digits decide a tie.
fn short_quotient(a: &Integer, b: &Integer, truncate: bool) -> Option<i128> {
    let mut xs = a.iter_u32_digits().rev();
    let mut ys = b.iter_u32_digits().rev();
    let negative = a.sign() != b.sign() && a.sign() != Sign::NoSign;
    let Some(extra) = xs.len().checked_sub(ys.len()) else {
        return Some(-i128::from(!truncate && negative));
    };
    if extra > 2 || ys.len() < 2 {
        return None;
    }

    // A and D are prefixes at the same scale S: |a| = A*S + x, |b| = D*S + y
    // with 0 <= x,y < S. Thus q = A/D is an upper bound: (q+1)*D >= A+1.
    let d = u64::from(ys.next()?) << 32 | u64::from(ys.next()?);
    let mut head = u128::from(xs.next()?);
    for _ in 0..=extra {
        head = head << 32 | u128::from(xs.next()?);
    }
    // Equal-length operands have a 64-bit prefix on both sides; extract their word
    // quotient with native division rather than a double-word division routine.
    let q = if extra == 0 {
        head as u64 / d
    } else {
        u64::try_from(head / u128::from(d)).ok()?
    };
    let mut delta = head - u128::from(q) * u128::from(d);
    let (q, inexact) = loop {
        // |a| - q*|b| = delta*S + x - q*y. Once delta >= q the difference
        // is strictly positive (q == 0 also implies |a| > 0 on this path).
        if delta >= u128::from(q) {
            break (q, true);
        }
        let Some(y) = ys.next() else {
            break (q, delta != 0);
        };
        let x = xs.next()?;
        let next = (delta << 32 | u128::from(x)).checked_sub(u128::from(q) * u128::from(y));
        let Some(next) = next else {
            // A negative prefix proves |a| < q*|b|. If D >= q-1, the original
            // A >= q*D >= (q-1)*(D+1) proves |a| > (q-1)*|b| as well.
            if q - 1 > d {
                return None;
            }
            break (q - 1, true);
        };
        delta = next;
    };
    let q = i128::from(q);
    Some(if negative {
        -q - i128::from(!truncate && inexact)
    } else {
        q
    })
}

/// Remainder only. Borrowed magnitude `%` also skips quotient allocation for small divisors.
fn modulo(a: &Integer, b: &Integer, truncate: bool) -> Integer {
    let (a_magnitude, b_magnitude) = (a.magnitude(), b.magnitude());
    let r = int::magnitude::near_radix_mod(a_magnitude, b_magnitude)
        .unwrap_or_else(|| int::magnitude::div_rem(a_magnitude, b_magnitude).1);
    signed_remainder(a, b, r, truncate)
}

fn signed_remainder(a: &Integer, b: &Integer, mut r: BigUint, truncate: bool) -> Integer {
    if truncate {
        return Integer::from_biguint(a.sign(), r);
    }
    if a.sign() != b.sign() && r != BigUint::ZERO {
        r = b.magnitude() - r;
    }
    Integer::from_biguint(b.sign(), r)
}

/// Integer floor quotient and same-sign-as-divisor remainder, from a single division.
pub fn floor_divmod(a: &Integer, b: &Integer) -> (Integer, Integer) {
    let (q, r) = int::magnitude::div_rem(a.magnitude(), b.magnitude());
    floor_adjust(a, b, q, r)
}

/// Signed floor quotient and remainder from the truncating division of the magnitudes.
fn floor_adjust(a: &Integer, b: &Integer, q: BigUint, r: BigUint) -> (Integer, Integer) {
    let mut q = Integer::from_biguint(a.sign() * b.sign(), q);
    let mut r = Integer::from_biguint(a.sign(), r);
    if r.sign() != Sign::NoSign && r.sign() != b.sign() {
        q -= 1_u32;
        r += b;
    }
    (q, r)
}

/// Exact comparisons between ints, bools and floats, including NaN's unordered semantics.
#[inline]
pub fn compare(a: Value, b: Value, op: RichOp) -> bool {
    crate::compare::fast_numeric(a, b, op).unwrap_or_else(|| compare_slow(a, b, op))
}

/// Numeric comparison after the immediate and inline exact-number leaves have declined.
pub(crate) fn compare_slow(a: Value, b: Value, op: RichOp) -> bool {
    if !a.is_float() && !b.is_float() {
        if let (Some(x), Some(y)) = (int::operand_small(a), int::operand_small(b)) {
            return op.holds(x.cmp(&y));
        }
        let (mut low_a, mut low_b) = ([0; 2], [0; 2]);
        if let Some((neg_a, x)) = int::limbs(&a, &mut low_a)
            && let Some((neg_b, y)) = int::limbs(&b, &mut low_b)
        {
            // Inline digits compare in place; nothing here allocates, so the borrows hold.
            return op.holds(match (neg_a, neg_b) {
                (false, false) => int::magnitude::order(x, y),
                (true, true) => int::magnitude::order(y, x),
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
            });
        }
        return op.holds(int::with_big(a, |x| int::with_big(b, |y| x.cmp(y))));
    }
    let (integer, float, reversed) = if b.is_float() {
        (a, b.as_f64(), false)
    } else {
        (b, a.as_f64(), true)
    };
    let op = if reversed { op.swapped() } else { op };
    if float.is_nan() {
        return op == RichOp::Ne;
    }
    if float.is_infinite() {
        return op.holds(if float.is_sign_positive() {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    if integer.is_int_or_bool() {
        return op.holds_f64(integer.as_int() as f64, float);
    }
    int::with_big(integer, |x| big_float_order(op, x, float))
}

/// `op` between an integer outside the immediate range and a finite float.
fn big_float_order(op: RichOp, x: &Integer, float: f64) -> bool {
    if x.bits() > 1024 {
        return op.holds(if x.sign() == Sign::Minus {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    let truncated = int::truncated_float(float);
    let mut order = x.cmp(&truncated);
    if order == Ordering::Equal && float.fract() != 0.0 {
        order = if float.is_sign_positive() {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    op.holds(order)
}

fn unsupported(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format!(
            "unsupported operand type(s) for {}: '{}' and '{}'",
            op.symbol(),
            rt.type_name(a),
            rt.type_name(b)
        ),
    )
}
