//! Literal validation and Python equality/repr for duplicate mapping keys.

use std::fmt::Write;

use frontend::ast::{Ast, Constant as Literal, Expr, ExprId, Operator, UnaryOp};
use unicode::isprintable;

use crate::code::{Constant, Int};

/// Recognizes the numeric and text literals permitted in patterns.
pub(super) fn literal(ast: &Ast, id: ExprId) -> Option<Constant> {
    match ast[id] {
        Expr::Constant { value, .. } => Some(match ast.constant(value) {
            Literal::None => Constant::None,
            Literal::Bool(value) => Constant::Bool(value),
            Literal::Ellipsis => return None,
            Literal::Int(value) => Constant::Int(Int::from_literal(value)),
            Literal::Float(value) => Constant::float(value),
            Literal::Complex(value) => Constant::complex(0.0, value),
            Literal::Str(value) => Constant::str(value),
            Literal::Bytes(value) => Constant::Bytes(value.into()),
        }),
        // CPython 3.15 accepts `+number` in patterns and folds it with `PyNumber_Positive`.
        Expr::UnaryOp {
            op: UnaryOp::UAdd,
            operand,
        } => match literal(ast, operand)? {
            value @ (Constant::Int(_) | Constant::Float(_) | Constant::Complex { .. }) => {
                Some(value)
            }
            _ => None,
        },
        Expr::UnaryOp {
            op: UnaryOp::USub,
            operand,
        } => match literal(ast, operand)? {
            Constant::Int(value) => Some(Constant::Int(value.negated())),
            Constant::Float(bits) => Some(Constant::float(-f64::from_bits(bits))),
            Constant::Complex { real, imag } => Some(Constant::complex(
                -f64::from_bits(real),
                -f64::from_bits(imag),
            )),
            _ => None,
        },
        Expr::BinOp {
            left,
            op: op @ (Operator::Add | Operator::Sub),
            right,
        } => {
            let real = match literal(ast, left)? {
                Constant::Int(value) => int_float(&value)?,
                Constant::Float(value) => f64::from_bits(value),
                _ => return None,
            };
            let Constant::Complex {
                real: right_real,
                imag,
            } = literal(ast, right)?
            else {
                return None;
            };
            if f64::from_bits(right_real) != 0.0 {
                return None;
            }
            let imag = f64::from_bits(imag);
            let right_real = f64::from_bits(right_real);
            let (real, imag) = if op == Operator::Sub {
                (real - right_real, -imag)
            } else {
                (real + right_real, imag)
            };
            Some(Constant::complex(real, imag))
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum Real<'a> {
    Integer(&'a Int),
    Small(i64),
    Float(f64),
}

fn number(value: &Constant) -> Option<(Real<'_>, f64)> {
    Some(match value {
        Constant::Bool(value) => (Real::Small(i64::from(*value)), 0.0),
        Constant::Int(value) => (Real::Integer(value), 0.0),
        Constant::Float(value) => (Real::Float(f64::from_bits(*value)), 0.0),
        Constant::Complex { real, imag } => {
            (Real::Float(f64::from_bits(*real)), f64::from_bits(*imag))
        }
        _ => return None,
    })
}

/// Compares literal keys using Python numeric equality rather than pool identity.
pub(super) fn equal(left: &Constant, right: &Constant) -> bool {
    if let (Some((left, left_imag)), Some((right, right_imag))) = (number(left), number(right)) {
        return left_imag == right_imag && real_equal(left, right);
    }
    left == right
}

fn real_equal(left: Real<'_>, right: Real<'_>) -> bool {
    match (left, right) {
        (Real::Integer(left), Real::Integer(right)) => left == right,
        (Real::Small(left), Real::Small(right)) => left == right,
        (Real::Integer(left), Real::Small(right)) | (Real::Small(right), Real::Integer(left)) => {
            *left == Int::Small(right)
        }
        (Real::Float(left), Real::Float(right)) => left == right,
        (Real::Integer(integer), Real::Float(float))
        | (Real::Float(float), Real::Integer(integer)) => int_equal_float(integer, float),
        (Real::Small(integer), Real::Float(float)) | (Real::Float(float), Real::Small(integer)) => {
            int_equal_float(&Int::Small(integer), float)
        }
    }
}

fn int_equal_float(integer: &Int, float: f64) -> bool {
    if !float.is_finite() || float.fract() != 0.0 {
        return false;
    }
    if let Int::Small(integer) = *integer {
        return float >= i64::MIN as f64
            && float < 9_223_372_036_854_775_808.0
            && float as i64 == integer;
    }
    let bits = float.abs().to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32 - 1023;
    if exponent < 63 {
        return false;
    }
    let Int::Big {
        negative,
        magnitude,
    } = integer
    else {
        unreachable!("small integers returned above")
    };
    if *negative != float.is_sign_negative() || magnitude.len() != exponent as usize / 32 + 1 {
        return false;
    }
    let significand = (bits & ((1u64 << 52) - 1)) | (1u64 << 52);
    let shift = exponent - 52;
    magnitude.iter().enumerate().all(|(index, &limb)| {
        let offset = index as i32 * 32 - shift;
        let expected = if offset >= 0 {
            significand.checked_shr(offset as u32).unwrap_or(0)
        } else {
            significand.checked_shl((-offset) as u32).unwrap_or(0)
        };
        limb == expected as u32
    })
}

fn int_float(value: &Int) -> Option<f64> {
    let Int::Big {
        negative,
        magnitude,
    } = value
    else {
        let Int::Small(value) = value else {
            unreachable!("an integer has two representations")
        };
        return Some(*value as f64);
    };
    let bits = (magnitude.len() - 1) * 32 + (32 - magnitude.last()?.leading_zeros()) as usize;
    if bits > 1024 {
        return None;
    }
    let shift = bits.saturating_sub(53);
    let bit = |position: usize| magnitude[position / 32] & (1 << (position % 32)) != 0;
    let mut significand = 0u64;
    for position in (shift..bits).rev() {
        significand = (significand << 1) | u64::from(bit(position));
    }
    if shift != 0 && bit(shift - 1) && (significand & 1 != 0 || (0..shift - 1).any(bit)) {
        significand += 1;
    }
    let mut exponent = bits - 1;
    if significand == 1 << 53 {
        significand >>= 1;
        exponent += 1;
    }
    if exponent >= 1024 {
        return None;
    }
    let sign = u64::from(*negative) << 63;
    let encoded = sign | ((exponent as u64 + 1023) << 52) | (significand & ((1 << 52) - 1));
    Some(f64::from_bits(encoded))
}

/// Formats the Python repr used in duplicate-key syntax errors.
pub(super) fn repr(value: &Constant) -> String {
    match value {
        Constant::None => "None".into(),
        Constant::Bool(value) => if *value { "True" } else { "False" }.into(),
        Constant::Int(value) => int_repr(value),
        Constant::Float(bits) => float_repr(f64::from_bits(*bits)),
        Constant::Complex { real, imag } => {
            complex_repr(f64::from_bits(*real), f64::from_bits(*imag))
        }
        Constant::Str(value) => quoted(value.as_py_str().code_points(), QuoteKind::String),
        Constant::Bytes(value) => quoted(value.iter().copied().map(u32::from), QuoteKind::Bytes),
        _ => unreachable!("only pattern literals have a diagnostic repr"),
    }
}

fn int_repr(value: &Int) -> String {
    let Int::Big {
        negative,
        magnitude,
    } = value
    else {
        let Int::Small(value) = value else {
            unreachable!("an integer has two representations")
        };
        return value.to_string();
    };
    let mut remaining = magnitude.to_vec();
    let mut chunks = Vec::new();
    while !remaining.is_empty() {
        let mut carry = 0u64;
        for limb in remaining.iter_mut().rev() {
            let value = (carry << 32) | u64::from(*limb);
            *limb = (value / 1_000_000_000) as u32;
            carry = value % 1_000_000_000;
        }
        chunks.push(carry as u32);
        while remaining.last() == Some(&0) {
            remaining.pop();
        }
    }
    let mut result = if *negative { "-".into() } else { String::new() };
    write!(
        result,
        "{}",
        chunks.pop().expect("a canonical big integer is nonzero")
    )
    .expect("writing to a string");
    for chunk in chunks.iter().rev() {
        write!(result, "{chunk:09}").expect("writing to a string");
    }
    result
}

fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        }
        .into();
    }
    let text = format!("{value:?}");
    if let Some((mantissa, exponent)) = text.split_once('e') {
        let exponent: i32 = exponent.parse().expect("Rust formats a decimal exponent");
        format!("{mantissa}e{exponent:+03}")
    } else {
        text
    }
}

fn complex_repr(real: f64, imag: f64) -> String {
    let component = |value| {
        let mut value = float_repr(value);
        if value.ends_with(".0") {
            value.truncate(value.len() - 2);
        }
        value
    };
    if real == 0.0 && !real.is_sign_negative() {
        format!("{}j", component(imag))
    } else {
        let sign = if imag.is_sign_negative() { '-' } else { '+' };
        format!("({}{sign}{}j)", component(real), component(imag.abs()))
    }
}

#[derive(Clone, Copy)]
enum QuoteKind {
    String,
    Bytes,
}

fn quoted(points: impl Iterator<Item = u32> + Clone, kind: QuoteKind) -> String {
    let quote =
        if points.clone().any(|point| point == 39) && !points.clone().any(|point| point == 34) {
            '"'
        } else {
            '\''
        };
    let mut result = String::new();
    if matches!(kind, QuoteKind::Bytes) {
        result.push('b');
    }
    result.push(quote);
    for point in points {
        match point {
            9 => result.push_str("\\t"),
            10 => result.push_str("\\n"),
            13 => result.push_str("\\r"),
            92 => result.push_str("\\\\"),
            point if point == u32::from(quote) => {
                result.push('\\');
                result.push(quote);
            }
            point
                if (matches!(kind, QuoteKind::String) && isprintable(point))
                    || (32..127).contains(&point) =>
            {
                result.push(char::from_u32(point).expect("printable code point is a scalar"));
            }
            point if point <= 0xff => {
                write!(result, "\\x{point:02x}").expect("writing to a string");
            }
            point if point <= 0xffff => {
                write!(result, "\\u{point:04x}").expect("writing to a string");
            }
            point => write!(result, "\\U{point:08x}").expect("writing to a string"),
        }
    }
    result.push(quote);
    result
}
