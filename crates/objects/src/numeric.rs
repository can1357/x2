//! Exact-number dispatch, arbitrary-precision arithmetic and mixed comparisons.

use core::cmp::Ordering;

use abi::Value;
use num_bigint::{BigInt as Integer, Sign};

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
            BinOp::Pow => return power_value(rt, a, y as u64),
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
    if let (Some(x), Some(y)) = (int::small(a), int::small(b))
        && let Some(result) = small_binary(rt, op, x, y)
    {
        return result;
    }
    if op == BinOp::MatMul {
        return Err(unsupported(rt, op, a, b));
    }
    int::with_big(a, |x| int::with_big(b, |y| integer_binary(rt, op, x, y)))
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

fn power_value(rt: &mut Rt, base: Value, mut exponent: u64) -> PyResult<Value> {
    let x = base.as_int();
    if exponent == 0 {
        return int::from_i64(rt, 1);
    }
    if x == 0 {
        return int::from_i64(rt, 0);
    }
    if x == 1 || x == -1 {
        return int::from_i64(rt, if x == -1 && exponent & 1 != 0 { -1 } else { 1 });
    }
    let mut result = int::from_i64(rt, 1)?;
    let mut factor = int::to_exact(rt, base)?;
    while exponent != 0 {
        if exponent & 1 != 0 {
            result = binary(rt, BinOp::Mul, result, factor)?;
        }
        exponent >>= 1;
        if exponent != 0 {
            factor = binary(rt, BinOp::Mul, factor, factor)?;
        }
    }
    Ok(result)
}

fn integer_binary(rt: &mut Rt, op: BinOp, x: &Integer, y: &Integer) -> PyResult<Value> {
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
            let (q, r) = floor_divmod(x, y);
            match op {
                BinOp::FloorDiv => int::from_big(rt, q),
                BinOp::Mod => int::from_big(rt, r),
                _ => {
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
    let mut r = floor_divmod(value, modulus).1;
    let mut old_t = Integer::from(0);
    let mut t = Integer::from(1);
    while r.sign() != Sign::NoSign {
        let q = &old_r / &r;
        let next_r = old_r - &q * &r;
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
    Ok(floor_divmod(&old_t, modulus).1)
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
    let mut result = Integer::from(1);
    let mut factor = base.clone();
    let mut power = power as u64;
    while power != 0 {
        if power & 1 != 0 {
            result *= &factor;
        }
        power >>= 1;
        if power != 0 {
            factor = &factor * &factor;
        }
    }
    int::from_big(rt, result)
}

/// Integer floor quotient and same-sign-as-divisor remainder.
pub fn floor_divmod(a: &Integer, b: &Integer) -> (Integer, Integer) {
    let mut q = a / b;
    let mut r = a % b;
    if r.sign() != Sign::NoSign && r.sign() != b.sign() {
        q -= 1;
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
