//! Compile-time evaluation of binary operations on constants, as CPython 3.14 folds them.
//!
//! CPython's optimizer folds a binary operation whose operands are both constants unless the
//! operation raises or its result would be large (`MAX_STR_SIZE` 4096 code points or bytes,
//! `MAX_COLLECTION_SIZE` 256 items, `MAX_INT_SIZE` 128 bits). This folds the cases that are
//! exact in `i64` and IEEE doubles and leaves every other one to run time, so a folded value
//! is always the value the operation would produce; a case CPython folds and this does not
//! costs only an instruction.

use frontend::ast::{Operator, PyString};

use crate::code::{Constant, Int};

/// Largest folded `str` or `bytes`, in code points or bytes (CPython's `MAX_STR_SIZE`).
const MAX_STR_SIZE: usize = 4096;
/// Largest folded tuple, in items (CPython's `MAX_COLLECTION_SIZE`).
const MAX_COLLECTION_SIZE: usize = 256;
/// Ints up to this magnitude convert to `float` exactly.
const EXACT_FLOAT_INT: i64 = 1 << 53;

/// The value of `left op right` when it can be computed now and cannot raise.
pub fn binary(op: Operator, left: &Constant, right: &Constant) -> Option<Constant> {
    match (left, right) {
        (Constant::Int(Int::Small(a)), Constant::Int(Int::Small(b))) => integer(op, *a, *b),
        (Constant::Float(_) | Constant::Int(_), Constant::Float(_) | Constant::Int(_)) => {
            float(op, as_float(left)?, as_float(right)?)
        }
        (Constant::Str(a), Constant::Str(b)) if op == Operator::Add => {
            let mut joined = a.clone();
            joined.push_py_str(b.as_py_str());
            Some(Constant::Str(joined))
        }
        (Constant::Str(text), Constant::Int(Int::Small(count)))
        | (Constant::Int(Int::Small(count)), Constant::Str(text))
            if op == Operator::Mult =>
        {
            let size = text.as_py_str().code_points().count();
            let times = repetitions(size, *count, MAX_STR_SIZE)?;
            let mut repeated = PyString::new();
            for _ in 0..times {
                repeated.push_py_str(text.as_py_str());
            }
            Some(Constant::Str(repeated))
        }
        (Constant::Bytes(a), Constant::Bytes(b)) if op == Operator::Add => {
            Some(Constant::Bytes([&a[..], &b[..]].concat().into()))
        }
        (Constant::Bytes(bytes), Constant::Int(Int::Small(count)))
        | (Constant::Int(Int::Small(count)), Constant::Bytes(bytes))
            if op == Operator::Mult =>
        {
            let times = repetitions(bytes.len(), *count, MAX_STR_SIZE)?;
            Some(Constant::Bytes(bytes.repeat(times).into()))
        }
        (Constant::Tuple(a), Constant::Tuple(b)) if op == Operator::Add => {
            Some(Constant::Tuple([&a[..], &b[..]].concat().into()))
        }
        (Constant::Tuple(items), Constant::Int(Int::Small(count)))
        | (Constant::Int(Int::Small(count)), Constant::Tuple(items))
            if op == Operator::Mult =>
        {
            let times = repetitions(items.len(), *count, MAX_COLLECTION_SIZE)?;
            Some(Constant::Tuple(items.repeat(times).into()))
        }
        _ => None,
    }
}

/// How many copies a sequence repetition makes, when the result stays within `limit`.
fn repetitions(size: usize, count: i64, limit: usize) -> Option<usize> {
    let times = usize::try_from(count.max(0)).ok()?;
    (size == 0 || times <= limit / size).then_some(times)
}

/// `a op b` on ints, with Python's floor division, modulo and shift semantics.
fn integer(op: Operator, a: i64, b: i64) -> Option<Constant> {
    let value = match op {
        Operator::Add => a.checked_add(b)?,
        Operator::Sub => a.checked_sub(b)?,
        Operator::Mult => a.checked_mul(b)?,
        Operator::FloorDiv => {
            let quotient = a.checked_div(b)?;
            if a % b != 0 && (a < 0) != (b < 0) {
                quotient - 1
            } else {
                quotient
            }
        }
        Operator::Mod => {
            let remainder = a.checked_rem(b)?;
            if remainder != 0 && (remainder < 0) != (b < 0) {
                remainder + b
            } else {
                remainder
            }
        }
        Operator::Pow => a.checked_pow(u32::try_from(b).ok()?)?,
        Operator::LShift if b >= 64 => (a == 0).then_some(0)?,
        Operator::LShift => i64::try_from(i128::from(a) << u32::try_from(b).ok()?).ok()?,
        Operator::RShift => a >> u32::try_from(b).ok()?.min(63),
        Operator::BitAnd => a & b,
        Operator::BitOr => a | b,
        Operator::BitXor => a ^ b,
        Operator::Div => return float(Operator::Div, exact_float(a)?, exact_float(b)?),
        Operator::MatMult => return None,
    };
    Some(Constant::Int(Int::Small(value)))
}

/// `a op b` on floats, for the operations that are a single IEEE operation and cannot raise.
fn float(op: Operator, a: f64, b: f64) -> Option<Constant> {
    let value = match op {
        Operator::Add => a + b,
        Operator::Sub => a - b,
        Operator::Mult => a * b,
        Operator::Div if b != 0.0 => a / b,
        _ => return None,
    };
    Some(Constant::float(value))
}

/// The float value of an int or float constant, when the conversion is exact.
fn as_float(value: &Constant) -> Option<f64> {
    match value {
        Constant::Float(bits) => Some(f64::from_bits(*bits)),
        Constant::Int(Int::Small(value)) => exact_float(*value),
        _ => None,
    }
}

/// `value` as a float, when it converts exactly.
fn exact_float(value: i64) -> Option<f64> {
    (-EXACT_FLOAT_INT..=EXACT_FLOAT_INT)
        .contains(&value)
        .then_some(value as f64)
}

#[cfg(test)]
mod tests {
    use frontend::ast::{Operator, PyStr};

    use super::binary;
    use crate::code::{ConstIdx, Constant, Int};

    fn int(value: i64) -> Constant {
        Constant::Int(Int::Small(value))
    }

    #[test]
    fn ints_fold_with_python_semantics() {
        // Oracle: -7 // 2 == -4, -7 % 2 == 1, 7 % -2 == -1, 2 ** 10 == 1024, -8 >> 1 == -4.
        assert_eq!(binary(Operator::FloorDiv, &int(-7), &int(2)), Some(int(-4)));
        assert_eq!(binary(Operator::Mod, &int(-7), &int(2)), Some(int(1)));
        assert_eq!(binary(Operator::Mod, &int(7), &int(-2)), Some(int(-1)));
        assert_eq!(binary(Operator::Pow, &int(2), &int(10)), Some(int(1024)));
        assert_eq!(binary(Operator::RShift, &int(-8), &int(1)), Some(int(-4)));
        assert_eq!(binary(Operator::LShift, &int(1), &int(3)), Some(int(8)));
        assert_eq!(
            binary(Operator::Div, &int(7), &int(2)),
            Some(Constant::float(3.5))
        );
    }

    #[test]
    fn raising_or_large_results_stay_at_run_time() {
        assert_eq!(binary(Operator::FloorDiv, &int(1), &int(0)), None);
        assert_eq!(binary(Operator::Div, &int(1), &int(0)), None);
        assert_eq!(binary(Operator::Pow, &int(2), &int(100)), None);
        assert_eq!(binary(Operator::Pow, &int(2), &int(-1)), None);
        assert_eq!(binary(Operator::LShift, &int(1), &int(-1)), None);
        assert_eq!(binary(Operator::Add, &int(i64::MAX), &int(1)), None);
        let x = Constant::str(PyStr::new("x"));
        assert_eq!(binary(Operator::Mult, &x, &int(4097)), None);
    }

    #[test]
    fn sequences_concatenate_and_repeat() {
        let ab = Constant::str(PyStr::new("ab"));
        let cd = Constant::str(PyStr::new("cd"));
        assert_eq!(
            binary(Operator::Add, &ab, &cd),
            Some(Constant::str(PyStr::new("abcd")))
        );
        assert_eq!(
            binary(Operator::Mult, &int(2), &ab),
            Some(Constant::str(PyStr::new("abab")))
        );
        assert_eq!(
            binary(Operator::Mult, &ab, &int(-1)),
            Some(Constant::str(PyStr::new("")))
        );
        let one = Constant::Tuple([ConstIdx::new(0)].into());
        let two = Constant::Tuple([ConstIdx::new(1)].into());
        assert_eq!(
            binary(Operator::Add, &one, &two),
            Some(Constant::Tuple([ConstIdx::new(0), ConstIdx::new(1)].into()))
        );
        assert_eq!(
            binary(Operator::Mult, &one, &int(2)),
            Some(Constant::Tuple([ConstIdx::new(0), ConstIdx::new(0)].into()))
        );
    }
}
