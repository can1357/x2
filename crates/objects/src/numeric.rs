//! Exact-number dispatch, arbitrary-precision arithmetic and mixed comparisons.

use core::cmp::Ordering;
use core::hint::black_box;

use abi::Value;
use num_bigint::{BigInt as Integer, BigUint, Sign};
use num_integer::Integer as _;

use crate::compare::RichOp;
use crate::error::{Exc, PyResult, Raised};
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
                return word_power(rt, x, y as u64);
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
    if let Some(x) = int::small(a)
        && let Some(y) = int::small(b)
        && let Some(result) = small_binary(rt, op, x, y)
    {
        return result;
    }
    if op == BinOp::MatMul {
        return Err(unsupported(rt, op, a, b));
    }
    if let Some(result) = medium_binary(rt, op, a, b) {
        return result;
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
                0 => int::from_i64(rt, 0),
                1 => int::to_exact(rt, other),
                _ => int::with_big(other, |x| int::from_big(rt, x * scalar)),
            };
        }
    }
    int::with_big(a, |x| int::with_big(b, |y| integer_binary(rt, op, a, x, y)))
}

/// `+`, `-`, `*`, `//`, `%` and `** 2` on exact ints whose digits are inline: the result is
/// computed straight into the one Python integer allocated (`int::from_fill`). `None` for
/// other operators and for wide operands.
fn medium_binary(rt: &mut Rt, op: BinOp, left: Value, right: Value) -> Option<PyResult<Value>> {
    use int::magnitude::{add, mul, order, quotient, remainder, sub, sub_from};

    let (op, square) = match op {
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::FloorDiv | BinOp::Mod => (op, false),
        BinOp::Pow if right == Value::int(2)? => (BinOp::Mul, true),
        _ => return None,
    };
    let (mut low_a, mut low_b) = ([0; 2], [0; 2]);
    let (neg_a, a) = int::limbs(&left, &mut low_a)?;
    let (neg_b, b) = int::limbs(if square { &left } else { &right }, &mut low_b)?;
    // The kernel, its operands, the result's sign and an upper bound on its limbs.
    let (op, a, b, negative, capacity) = match op {
        BinOp::Add | BinOp::Sub => {
            let neg_b = neg_b ^ (op == BinOp::Sub);
            if neg_a == neg_b {
                (BinOp::Add, a, b, neg_a, a.len().max(b.len()) + 1)
            } else if order(a, b).is_lt() {
                (BinOp::Sub, b, a, neg_b, b.len())
            } else {
                (BinOp::Sub, a, b, neg_a, a.len())
            }
        }
        BinOp::Mul => (op, a, b, neg_a != neg_b, a.len() + b.len()),
        BinOp::FloorDiv | BinOp::Mod if b.is_empty() => {
            return Some(Err(rt.raise(Exc::ZeroDivisionError, "division by zero")));
        }
        BinOp::FloorDiv => {
            let negative = neg_a != neg_b;
            if order(a, b).is_lt() {
                // `|left| < |right|`: 0, or -1 for a nonzero `left` of the other sign.
                return Some(int::from_i64(rt, -i64::from(negative && !a.is_empty())));
            }
            // Flooring a negative quotient adds one to its magnitude, which can carry.
            let capacity = a.len() - b.len() + 1 + usize::from(negative);
            (op, a, b, negative, capacity)
        }
        _ => {
            if neg_a == neg_b && order(a, b).is_lt() {
                return Some(int::to_exact(rt, left));
            }
            (op, a, b, neg_b, b.len())
        }
    };
    let result = int::from_fill(rt, negative, capacity, |out| match op {
        BinOp::Add => add(a, b, out),
        BinOp::Sub => sub(a, b, out),
        BinOp::Mul => mul(a, b, out),
        BinOp::FloorDiv => {
            if quotient(a, b, out) && negative {
                for digit in out.iter_mut() {
                    let carry;
                    (*digit, carry) = digit.overflowing_add(1);
                    if !carry {
                        break;
                    }
                }
            }
            out.len()
        }
        _ => {
            // Floor modulo: a nonzero remainder of operands with different signs is `b - r`.
            let len = remainder(a, b, out);
            if neg_a != neg_b && out[..len].iter().any(|&digit| digit != 0) {
                sub_from(b, out, len)
            } else {
                len
            }
        }
    });
    // `a` and `b` may borrow the operands' payloads, which only these values keep alive.
    black_box((left, right));
    Some(result)
}

/// `x op y` for `i128` operands when machine words compute it exactly; `None` sends
/// overflow, true division, powers and every error case to the arbitrary-precision path.
#[inline]
pub fn small_binary(rt: &mut Rt, op: BinOp, x: i128, y: i128) -> Option<PyResult<Value>> {
    let value = match op {
        BinOp::Add => x.checked_add(y)?,
        BinOp::Sub => x.checked_sub(y)?,
        BinOp::Mul => match (i64::try_from(x), i64::try_from(y)) {
            (Ok(x), Ok(y)) => i128::from(x) * i128::from(y),
            _ => x.checked_mul(y)?,
        },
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
        BinOp::FloorDiv | BinOp::Mod | BinOp::DivMod if y != 0 && (x != i128::MIN || y != -1) => {
            let mut q = x / y;
            let mut r = x % y;
            if r != 0 && (r < 0) != (y < 0) {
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
    Some(int::from_i128(rt, value))
}

fn integer_binary(
    rt: &mut Rt,
    op: BinOp,
    left: Value,
    x: &Integer,
    y: &Integer,
) -> PyResult<Value> {
    match op {
        BinOp::Add => int::from_big(rt, x + y),
        BinOp::Sub => int::from_big(rt, x - y),
        BinOp::Mul => int::from_big(rt, x * y),
        BinOp::And => int::from_big(rt, x & y),
        BinOp::Or => int::from_big(rt, x | y),
        BinOp::Xor => int::from_big(rt, x ^ y),
        BinOp::TrueDiv => int::ratio_to_f64(rt, x, y).map(Value::from_f64),
        BinOp::FloorDiv | BinOp::Mod | BinOp::DivMod => {
            if y.sign() == Sign::NoSign {
                return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
            }
            match op {
                BinOp::FloorDiv => match short_floor_quotient(x, y) {
                    Some(q) => int::from_i128(rt, q),
                    None => int::from_big(rt, floor_div(x, y)),
                },
                BinOp::Mod => {
                    if x.bits() <= y.bits() {
                        match x.magnitude().cmp(y.magnitude()) {
                            Ordering::Less if x.sign() == y.sign() || x.sign() == Sign::NoSign => {
                                return int::to_exact(rt, left);
                            }
                            Ordering::Less => return int::from_big(rt, x + y),
                            Ordering::Equal => return int::from_i64(rt, 0),
                            // Equal bit lengths imply |x| < 2*|y|.
                            Ordering::Greater => {
                                let r = x.magnitude() - y.magnitude();
                                return int::from_big(rt, signed_remainder(x, y, r));
                            }
                        }
                    }
                    int::from_big(rt, floor_mod(x, y))
                }
                _ => {
                    if x.magnitude() < y.magnitude() {
                        // CPython's `long_divrem` shortcut: the quotient is 0 and the
                        // remainder `x` itself, or -1 and `x + y` when the signs differ.
                        let (q, r) = if x.sign() == y.sign() || x.sign() == Sign::NoSign {
                            (int::from_i64(rt, 0)?, int::to_exact(rt, left)?)
                        } else {
                            (int::from_i64(rt, -1)?, int::from_big(rt, x + y)?)
                        };
                        return tuple::from_slice(rt, &[q, r]);
                    }
                    let (q, r) = floor_divmod(x, y);
                    let q = int::from_big(rt, q)?;
                    let r = int::from_big(rt, r)?;
                    tuple::from_slice(rt, &[q, r])
                }
            }
        }
        BinOp::LShift | BinOp::RShift => {
            if y.sign() == Sign::Minus {
                return Err(rt.raise(Exc::ValueError, "negative shift count"));
            }
            if x.sign() == Sign::NoSign {
                return int::from_i64(rt, 0);
            }
            if op == BinOp::RShift
                && (y.bits() > 63
                    || int::integer_i64(y).is_none_or(|count| count as u64 >= x.bits()))
            {
                return int::from_i64(rt, if x.sign() == Sign::Minus { -1 } else { 0 });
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
                int::from_big(rt, x << count as usize)
            } else {
                int::from_big(rt, x >> count as usize)
            }
        }
        BinOp::Pow => power_integer(rt, x, y),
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
            return Ok(result);
        }
    }
    if op == UnaryOp::Pos {
        return int::to_exact(rt, a);
    }
    if let Some(x) = int::small(a) {
        let value = match op {
            UnaryOp::Neg | UnaryOp::Abs if x == i128::MIN => None,
            UnaryOp::Neg => Some(-x),
            UnaryOp::Abs => Some(x.abs()),
            UnaryOp::Invert => Some(!x),
            UnaryOp::Pos => unreachable!("handled above"),
        };
        if let Some(value) = value {
            return int::from_i128(rt, value);
        }
    }
    int::with_big(a, |x| match op {
        UnaryOp::Neg => int::from_big(rt, -x),
        UnaryOp::Abs if x.sign() == Sign::Minus => int::from_big(rt, -x),
        UnaryOp::Abs => int::to_exact(rt, a),
        UnaryOp::Invert => int::from_big(rt, !x),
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
    let mut r = floor_mod(value, modulus);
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
    Ok(floor_mod(&old_t, modulus))
}

fn power_integer(rt: &mut Rt, base: &Integer, exponent: &Integer) -> PyResult<Value> {
    if exponent.sign() == Sign::Minus {
        let b = int::big_to_f64(rt, base)?;
        let e = int::big_to_f64(rt, exponent)?;
        return float::binary(rt, BinOp::Pow, b, e);
    }
    if exponent.sign() == Sign::NoSign {
        return int::from_i64(rt, 1);
    }
    if base.sign() == Sign::NoSign {
        return int::from_i64(rt, 0);
    }
    if base.magnitude().bits() == 1 {
        return int::from_i64(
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
        return word_power(rt, word, power as u64);
    }
    // The backend's inherent pow accepts u32. Keep all intermediate digits there,
    // not in Python heap objects. For larger exponents, peel only the excess bits.
    fn pow(base: &Integer, exponent: u64) -> Integer {
        if exponent == 2 {
            return base * base;
        }
        if let Ok(exp) = u32::try_from(exponent) {
            return base.pow(exp);
        }
        let half = pow(base, exponent >> 1);
        let square = &half * &half;
        if exponent & 1 == 0 {
            square
        } else {
            square * base
        }
    }
    int::from_big(rt, pow(base, power as u64))
}

/// Square from the high exponent bit down so every non-square multiply uses the
/// original machine-word base, not a second growing bigint.
fn word_power(rt: &mut Rt, base: i64, exponent: u64) -> PyResult<Value> {
    let Some(top) = exponent.checked_ilog2() else {
        return int::from_i64(rt, 1);
    };
    let word = base.unsigned_abs();
    let mut magnitude = BigUint::from(word);
    if word > 1 {
        for bit in (0..top).rev() {
            magnitude = &magnitude * &magnitude;
            if exponent & (1 << bit) != 0 {
                magnitude *= word;
            }
        }
    }
    let sign = if base < 0 && !exponent.is_multiple_of(2) {
        Sign::Minus
    } else {
        Sign::Plus
    };
    int::from_big(rt, Integer::from_biguint(sign, magnitude))
}

/// Floor quotient when the magnitude quotient fits a word and its leading digits settle
/// the comparison. Neither operand is copied, even when their low digits decide a tie.
fn short_floor_quotient(a: &Integer, b: &Integer) -> Option<i128> {
    let mut xs = a.iter_u32_digits().rev();
    let mut ys = b.iter_u32_digits().rev();
    let negative = a.sign() != b.sign() && a.sign() != Sign::NoSign;
    let Some(extra) = xs.len().checked_sub(ys.len()) else {
        return Some(-i128::from(negative));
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
    let q = u64::try_from(head / u128::from(d)).ok()?;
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
        -q - i128::from(inexact)
    } else {
        q
    })
}

/// Remainder only. Borrowed magnitude `%` also skips quotient allocation for small divisors.
fn floor_mod(a: &Integer, b: &Integer) -> Integer {
    let (a_magnitude, b_magnitude) = (a.magnitude(), b.magnitude());
    let r = int::magnitude::near_radix_mod(a_magnitude, b_magnitude)
        .or_else(|| int::magnitude::short_quotient_divrem(a_magnitude, b_magnitude).map(|(_, r)| r))
        .unwrap_or_else(|| a_magnitude % b_magnitude);
    signed_remainder(a, b, r)
}

fn signed_remainder(a: &Integer, b: &Integer, mut r: BigUint) -> Integer {
    if a.sign() != b.sign() && r != BigUint::ZERO {
        r = b.magnitude() - r;
    }
    Integer::from_biguint(b.sign(), r)
}

/// Integer floor quotient and same-sign-as-divisor remainder, from a single division.
pub fn floor_divmod(a: &Integer, b: &Integer) -> (Integer, Integer) {
    match int::magnitude::short_quotient_divrem(a.magnitude(), b.magnitude()) {
        Some((q, r)) => floor_adjust(a, b, q, r),
        None => a.div_mod_floor(b),
    }
}

/// Floor quotient only.
fn floor_div(a: &Integer, b: &Integer) -> Integer {
    match int::magnitude::short_quotient_divrem(a.magnitude(), b.magnitude()) {
        Some((q, r)) => floor_adjust(a, b, q, r).0,
        None => a.div_floor(b),
    }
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
pub fn compare(a: Value, b: Value, op: RichOp) -> bool {
    if a.is_float() && b.is_float() {
        return op.holds_f64(a.as_f64(), b.as_f64());
    }
    if !a.is_float() && !b.is_float() {
        if a.is_int_or_bool() && b.is_int_or_bool() {
            return op.holds(a.int_cmp(b));
        }
        if a.is_int_or_bool() {
            return op.holds(if int::is_negative(b) {
                Ordering::Greater
            } else {
                Ordering::Less
            });
        }
        if b.is_int_or_bool() {
            return op.holds(if int::is_negative(a) {
                Ordering::Less
            } else {
                Ordering::Greater
            });
        }
        if let (Some(x), Some(y)) = (int::small(a), int::small(b)) {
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
