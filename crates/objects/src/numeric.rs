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
    integer_fallback::<false>(rt, int::Output::Python, op, a, b)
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
        BinOp::And => return medium_bitwise::<TRUNCATE>(rt, out, Bitwise::And, left, right),
        BinOp::Or => return medium_bitwise::<TRUNCATE>(rt, out, Bitwise::Or, left, right),
        BinOp::Xor => return medium_bitwise::<TRUNCATE>(rt, out, Bitwise::Xor, left, right),
        BinOp::LShift | BinOp::RShift => return medium_shift::<TRUNCATE>(rt, out, op == BinOp::LShift, left, right),
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::FloorDiv | BinOp::Mod => (op, false),
        BinOp::Pow if right == Value::int(2)? => (BinOp::Mul, true),
        _ => return None,
    };
    let (mut low_a, mut low_b) = ([0; 2], [0; 2]);
    let (neg_a, a) = int::limbs(&left, &mut low_a)?;
    let (neg_b, b) = int::limbs(if square { &left } else { &right }, &mut low_b)?;
    let rhs = if square { left } else { right };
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
    if !matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::FloorDiv | BinOp::Mod) {
        return None;
    }
    let (neg_a, a) = left.magnitude()?;
    let (neg_b, b) = right.magnitude()?;
    let out = int::Output::Js(left.ty());
    let lhs = (left.value(rt), neg_a, a);
    let rhs = right.value(rt);
    if let Some(b4) = b.as_array::<4>()
        && let Some(result) = four_limb::<true>(rt, out, op, lhs, (rhs, neg_b, b4))
    {
        return Some(result);
    }
    Some(magnitude_arithmetic::<true>(rt, out, op, lhs, (rhs, neg_b, b)))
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
            let capacity = a.len() - b.len() + 1 + usize::from(!TRUNCATE && negative);
            int::from_fill::<TRUNCATE>(rt, ty, negative, capacity, |dest| {
                if quotient(a, b, dest) && !TRUNCATE && negative {
                    for digit in &mut *dest {
                        let carry;
                        (*digit, carry) = digit.overflowing_add(1);
                        if !carry {
                            break;
                        }
                    }
                }
                dest.len()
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
    use int::magnitude::{add, order, sub};
    if neg_a == neg_b {
        int::from_fill::<JS>(rt, ty, neg_a, a.len().max(b.len()) + 1, |dest| add(a, b, dest))
    } else {
        let (big, small, neg) = if order(a, b).is_lt() { (b, a, neg_b) } else { (a, b, neg_a) };
        int::from_fill::<JS>(rt, ty, neg, big.len(), |dest| sub(big, small, dest))
    }
}

/// `&`, `|` or `^` of exact ints whose digits are inline, on their two's complements (as
/// Python and JS define them for negative operands); `None` for wide operands.
fn medium_bitwise<const TRUNCATE: bool>(rt: &mut Rt, out: int::Output, op: Bitwise, left: Value, right: Value) -> Option<PyResult<Value>> {
    let (mut low_a, mut low_b) = ([0; 2], [0; 2]);
    let (neg_a, a) = int::limbs(&left, &mut low_a)?;
    let (neg_b, b) = int::limbs(&right, &mut low_b)?;
    // AND with a nonnegative machine word needs only the other operand's low word,
    // even when that operand is negative (two's complement) or hundreds of bits long.
    if op == Bitwise::And {
        let masked = if !neg_b && b.len() <= 1 {
            Some((a, neg_a, b))
        } else if !neg_a && a.len() <= 1 {
            Some((b, neg_b, a))
        } else {
            None
        };
        if let Some((words, negative, mask)) = masked {
            let lo = words.first().copied().unwrap_or(0);
            let lo = if negative { lo.wrapping_neg() } else { lo };
            return Some(out.word(rt, i128::from(lo & mask.first().copied().unwrap_or(0))));
        }
    }
    let capacity = a.len().max(b.len()) + 1;
    let negative = op.negative(neg_a, neg_b);
    let result = int::from_fill::<TRUNCATE>(rt, out.ty(rt), negative, capacity, |dest| {
        int::magnitude::bitwise(op, (neg_a, a), (neg_b, b), dest)
    });
    // `a` and `b` may borrow the operands' payloads, which only these values keep alive.
    black_box((left, right));
    Some(result)
}

/// `left << count` (`left_shift`) or the flooring `left >> count` of an exact int whose
/// digits are inline, by an immediate nonnegative `count`; `None` for any other count, a wide
/// operand, or a result wider than the inline scratch (the general path decides those).
fn medium_shift<const TRUNCATE: bool>(rt: &mut Rt, out: int::Output, left_shift: bool, left: Value, count: Value) -> Option<PyResult<Value>> {
    let count = usize::try_from(count.is_int_or_bool().then(|| count.as_int())?).ok()?;
    let mut low = [0; 2];
    let (negative, a) = int::limbs(&left, &mut low)?;
    let Some(&top) = a.last() else {
        return Some(out.word(rt, 0));
    };
    let result = if left_shift {
        let capacity = a.len().checked_add(count / 64 + 1).filter(|&n| n <= 2 * int::MEDIUM_LIMBS)?;
        int::from_fill::<TRUNCATE>(rt, out.ty(rt), negative, capacity, |dest| int::magnitude::shift_left(a, count, dest))
    } else {
        if count >= 64 * (a.len() - 1) + top.bit_width() as usize {
            return Some(out.word(rt, -i128::from(negative)));
        }
        // Flooring a negative quotient adds one to its magnitude when a set bit was lost.
        int::from_fill::<TRUNCATE>(rt, out.ty(rt), negative, a.len() - count / 64 + 1, |dest| {
            let (len, lost) = int::magnitude::shift_right(a, count, dest);
            if !(negative && lost) {
                return len;
            }
            for digit in &mut dest[..=len] {
                let carry;
                (*digit, carry) = digit.overflowing_add(1);
                if !carry {
                    break;
                }
            }
            len + 1
        })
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
