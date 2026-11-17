//! Python complex numbers, stored in two traced immediate-float fields.

use abi::{ObjKind, Value};

use crate::call;
use crate::compare::RichOp;
use crate::error::{Exc, PyResult};
use crate::instance::Instance;
use crate::layout::Gc;
use crate::names::Slot;
use crate::number::{self, BinOp};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type};
use crate::{float, format as formatting, int, mro, numeric, typeops, warnings};

/// Installs the complex object's two-float layout and its method namespace.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.set_builtin_layout(
        BuiltinType::Complex,
        InstanceLayout {
            fields: 2,
            basic_size: size_of::<Instance>() as u32,
            ..InstanceLayout::family(ObjKind::Instance)
        },
    );
    rt.set_builtin_methods(BuiltinType::Complex, COMPLEX_METHODS);
    Ok(())
}

/// Constructs an exact complex number, preserving zero signs and canonicalizing NaNs.
pub fn new(rt: &mut Rt, real: f64, imag: f64) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::Complex);
    construct(rt, ty, (real, imag))
}

fn construct(rt: &mut Rt, ty: Gc<Type>, (real, imag): (f64, f64)) -> PyResult<Value> {
    new_subclass(rt, ty, real, imag)
}

/// A new instance of `ty` (`complex` or a complex subclass) storing `real` and `imag`, which
/// [`parts`] reads.
pub fn new_subclass(rt: &mut Rt, ty: Gc<Type>, real: f64, imag: f64) -> PyResult<Value> {
    let object = rt.alloc::<Instance>(ty, size_of::<Instance>())?;
    object.fields().set(rt, 0, Value::from_f64(real));
    object.fields().set(rt, 1, Value::from_f64(imag));
    Ok(object.value(rt))
}

/// Extracts real and imaginary components of a complex or complex subclass instance.
pub fn parts(rt: &Rt, number: Value) -> Option<(f64, f64)> {
    if !number.is_obj() {
        return None;
    }
    let ty = rt.type_of(number);
    if ty != rt.ty(BuiltinType::Complex) && !mro::is_subtype(ty, rt.ty(BuiltinType::Complex)) {
        return None;
    }
    let fields = rt.fields(number)?;
    Some((fields.get(0).as_f64(), fields.get(1).as_f64()))
}

/// Returns the numeric hash, consistent with real numbers when the imaginary part is zero.
pub fn hash(real: f64, imag: f64) -> i64 {
    let result = float::hash(real).wrapping_add(1_000_003_i64.wrapping_mul(float::hash(imag)));
    if result == -1 { -2 } else { result }
}

fn component_text(number: f64) -> String {
    let mut text = float::repr_text(number);
    if text.ends_with(".0") {
        text.truncate(text.len() - 2);
    }
    text
}

/// Returns CPython's representation of a complex value's components.
pub fn repr_text(real: f64, imag: f64) -> String {
    if real == 0.0 && real.is_sign_positive() {
        return format!("{}j", component_text(imag));
    }
    let sign = if imag.is_sign_negative() && !imag.is_nan() {
        '-'
    } else {
        '+'
    };
    format!(
        "({}{}{}j)",
        component_text(real),
        sign,
        component_text(imag.abs())
    )
}

/// Formats a complex number as a newly allocated Python str.
pub fn repr(rt: &mut Rt, real: f64, imag: f64) -> PyResult<Value> {
    string::from_str(rt, &repr_text(real, imag))
}

/// Dispatches supported arithmetic on complex components.
pub fn binary(rt: &mut Rt, op: BinOp, a: (f64, f64), b: (f64, f64)) -> PyResult<Value> {
    let result = match op {
        BinOp::Add => (a.0 + b.0, a.1 + b.1),
        BinOp::Sub => (a.0 - b.0, a.1 - b.1),
        BinOp::Mul => product(a, b),
        BinOp::TrueDiv => {
            if b.0 == 0.0 && b.1 == 0.0 {
                return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
            }
            quotient(a, b)
        }
        BinOp::Pow => power(rt, a, b)?,
        _ => {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "unsupported operand type(s) for {}: 'complex' and 'complex'",
                    op.symbol()
                ),
            ));
        }
    };
    new(rt, result.0, result.1)
}

const fn boxed_infinity(value: f64) -> f64 {
    (if value.is_infinite() {
        1.0_f64
    } else {
        0.0_f64
    })
    .copysign(value)
}
const fn nan_to_zero(value: f64) -> f64 {
    if value.is_nan() {
        0.0_f64.copysign(value)
    } else {
        value
    }
}

#[expect(
    clippy::useless_let_if_seq,
    reason = "each branch also normalises the operands in place, as the C99 algorithm is written"
)]
fn product((mut a, mut b): (f64, f64), (mut c, mut d): (f64, f64)) -> (f64, f64) {
    let (ac, bd, ad, bc) = (a * c, b * d, a * d, b * c);
    let mut result = (ac - bd, ad + bc);
    if result.0.is_nan() && result.1.is_nan() {
        let mut recalculate = if a.is_infinite() || b.is_infinite() {
            a = boxed_infinity(a);
            b = boxed_infinity(b);
            c = nan_to_zero(c);
            d = nan_to_zero(d);
            true
        } else {
            false
        };
        if c.is_infinite() || d.is_infinite() {
            c = boxed_infinity(c);
            d = boxed_infinity(d);
            a = nan_to_zero(a);
            b = nan_to_zero(b);
            recalculate = true;
        }
        if !recalculate
            && (ac.is_infinite() || bd.is_infinite() || ad.is_infinite() || bc.is_infinite())
        {
            a = nan_to_zero(a);
            b = nan_to_zero(b);
            c = nan_to_zero(c);
            d = nan_to_zero(d);
            recalculate = true;
        }
        if recalculate {
            result = (
                f64::INFINITY * (a * c - b * d),
                f64::INFINITY * (a * d + b * c),
            );
        }
    }
    result
}

fn quotient(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let mut result = if b.0.abs() >= b.1.abs() {
        let ratio = b.1 / b.0;
        let denominator = b.0 + b.1 * ratio;
        (
            (a.0 + a.1 * ratio) / denominator,
            (a.1 - a.0 * ratio) / denominator,
        )
    } else if b.1.abs() >= b.0.abs() {
        let ratio = b.0 / b.1;
        let denominator = b.0 * ratio + b.1;
        (
            (a.0 * ratio + a.1) / denominator,
            (a.1 * ratio - a.0) / denominator,
        )
    } else {
        (f64::NAN, f64::NAN)
    };
    if result.0.is_nan() && result.1.is_nan() {
        if (a.0.is_infinite() || a.1.is_infinite()) && b.0.is_finite() && b.1.is_finite() {
            let (x, y) = (boxed_infinity(a.0), boxed_infinity(a.1));
            result = (
                f64::INFINITY * (x * b.0 + y * b.1),
                f64::INFINITY * (y * b.0 - x * b.1),
            );
        } else if (b.0.is_infinite() || b.1.is_infinite()) && a.0.is_finite() && a.1.is_finite() {
            let (x, y) = (boxed_infinity(b.0), boxed_infinity(b.1));
            result = (0.0 * (a.0 * x + a.1 * y), 0.0 * (a.1 * x - a.0 * y));
        }
    }
    result
}

fn power(rt: &mut Rt, a: (f64, f64), b: (f64, f64)) -> PyResult<(f64, f64)> {
    if b == (0.0, 0.0) {
        return Ok((1.0, 0.0));
    }
    if a == (0.0, 0.0) {
        if b.1 != 0.0 || b.0 < 0.0 {
            return Err(rt.raise(
                Exc::ZeroDivisionError,
                "zero to a negative or complex power",
            ));
        }
        return Ok((0.0, 0.0));
    }
    let result = if b.1 == 0.0 && b.0 == b.0.floor() && b.0.abs() <= 100.0 {
        let mut power = b.0.abs() as u64;
        let mut result = (1.0, 0.0);
        let mut factor = a;
        while power != 0 {
            if power & 1 != 0 {
                result = product(result, factor);
            }
            power >>= 1;
            if power != 0 {
                factor = product(factor, factor);
            }
        }
        if b.0 < 0.0 {
            if result == (0.0, 0.0) {
                return Err(rt.raise(
                    Exc::ZeroDivisionError,
                    "zero to a negative or complex power",
                ));
            }
            quotient((1.0, 0.0), result)
        } else {
            result
        }
    } else {
        let magnitude = a.0.hypot(a.1);
        let mut length = magnitude.powf(b.0);
        let angle = a.1.atan2(a.0);
        let mut phase = angle * b.0;
        if b.1 != 0.0 {
            length *= (-angle * b.1).exp();
            phase += b.1 * magnitude.ln();
        }
        (length * phase.cos(), length * phase.sin())
    };
    if result.0.is_infinite() || result.1.is_infinite() {
        return Err(rt.raise(Exc::OverflowError, "complex exponentiation"));
    }
    Ok(result)
}

fn special_complex(rt: &mut Rt, number: Value) -> PyResult<Option<(f64, f64)>> {
    let Some(result) = call::call_slot(rt, Slot::Complex, number, &[])? else {
        return Ok(None);
    };
    let Some(parts) = parts(rt, result) else {
        return Err(typeops::bad_result(
            rt,
            number,
            "__complex__",
            "a complex",
            result,
        ));
    };
    warnings::complex_subclass_result(rt, number, result)?;
    Ok(Some(parts))
}

/// Converts any number to its complex components as `PyComplex_AsCComplex` does.
///
/// A complex (or subclass) instance gives its stored value; otherwise `__complex__` (whose
/// result must be a complex), then `PyFloat_AsDouble` with a zero imaginary part.
pub fn as_c_complex(rt: &mut Rt, number: Value) -> PyResult<(f64, f64)> {
    protocol_value(rt, number)
}

fn protocol_value(rt: &mut Rt, number: Value) -> PyResult<(f64, f64)> {
    if let Some(parts) = parts(rt, number) {
        return Ok(parts);
    }
    if let Some(parts) = special_complex(rt, number)? {
        return Ok(parts);
    }
    number::as_f64(rt, number).map(|value| (value, 0.0))
}

fn complex_new(rt: &mut Rt, cls: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let values = int::bind(rt, "complex", ["real", "imag"], 0, 2, 0, args, kwnames)?;
    let cls = Gc::<Type>::downcast(cls).expect("class receiver");
    if args.len() == 1 && int::keyword_len(kwnames) == 0 {
        let arg = args[0];
        if cls == rt.ty(BuiltinType::Complex) && rt.is_exact(arg, BuiltinType::Complex) {
            return Ok(arg);
        }
        let number = if let Some(text) = Gc::<Str>::downcast(arg) {
            parse(rt, text)?
        } else {
            if parts(rt, arg).is_none()
                && rt.type_of(arg).slot(Slot::Complex).is_none()
                && rt.type_of(arg).slot(Slot::Float).is_none()
                && rt.type_of(arg).slot(Slot::Index).is_none()
            {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "complex() argument must be a string or a number, not {}",
                        rt.type_name(arg)
                    ),
                ));
            }
            if let Some(parts) = special_complex(rt, arg)? {
                parts
            } else {
                (number::as_f64(rt, arg)?, 0.0)
            }
        };
        return construct(rt, cls, number);
    }
    let real = values[0];
    let imaginary = values[1];
    let (mut re, real_complex) = if real.is_missing() {
        ((0.0, 0.0), false)
    } else if let Some(parts) = special_complex(rt, real)? {
        (parts, true)
    } else if let Some(parts) = parts(rt, real) {
        (parts, true)
    } else {
        if float::value(rt, real).is_none()
            && rt.type_of(real).slot(Slot::Float).is_none()
            && rt.type_of(real).slot(Slot::Index).is_none()
        {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "complex() argument 'real' must be a real number, not {}",
                    rt.type_name(real)
                ),
            ));
        }
        ((number::to_float(rt, real)?.as_f64(), 0.0), false)
    };
    if real_complex {
        warnings::complex_argument(rt, "real", real)?;
    }
    if imaginary.is_missing() {
        return construct(rt, cls, re);
    }
    let im = if let Some(parts) = parts(rt, imaginary) {
        warnings::complex_argument(rt, "imag", imaginary)?;
        parts
    } else {
        if float::value(rt, imaginary).is_none()
            && rt.type_of(imaginary).slot(Slot::Float).is_none()
            && rt.type_of(imaginary).slot(Slot::Index).is_none()
        {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "complex() argument 'imag' must be a real number, not {}",
                    rt.type_name(imaginary)
                ),
            ));
        }
        (number::to_float(rt, imaginary)?.as_f64(), 0.0)
    };
    if parts(rt, imaginary).is_some() {
        re.0 -= im.1;
    }
    let imag = if real_complex { im.0 + re.1 } else { im.0 };
    construct(rt, cls, (re.0, imag))
}

fn parse(rt: &mut Rt, text: Gc<Str>) -> PyResult<(f64, f64)> {
    let points: Vec<u32> = string::code_points(text).collect();
    let start = points
        .iter()
        .position(|cp| !int::numeric_space(*cp))
        .unwrap_or(points.len());
    let end = points
        .iter()
        .rposition(|cp| !int::numeric_space(*cp))
        .map_or(start, |i| i + 1);
    let mut points = &points[start..end];
    if points.first() == Some(&40) {
        if points.last() != Some(&41) {
            return malformed(rt);
        }
        points = &points[1..points.len() - 1];
        let start = points
            .iter()
            .position(|cp| !int::numeric_space(*cp))
            .unwrap_or(points.len());
        let end = points
            .iter()
            .rposition(|cp| !int::numeric_space(*cp))
            .map_or(start, |i| i + 1);
        points = &points[start..end];
    }
    if points.is_empty() || points.iter().any(|cp| int::numeric_space(*cp)) {
        return malformed(rt);
    }
    let original = text.value(rt);
    let imaginary = matches!(points.last(), Some(106 | 74));
    if !imaginary {
        return Ok((parse_component(rt, original, points)?, 0.0));
    }
    points = &points[..points.len() - 1];
    let split = (1..points.len())
        .find(|&i| matches!(points[i], 43 | 45) && !matches!(points[i - 1], 101 | 69));
    let (real, imaginary) = if let Some(index) = split {
        (
            parse_component(rt, original, &points[..index])?,
            &points[index..],
        )
    } else {
        (0.0, points)
    };
    let imaginary = match imaginary {
        [] | [43] => 1.0,
        [45] => -1.0,
        points => parse_component(rt, original, points)?,
    };
    Ok((real, imaginary))
}

fn parse_component(rt: &mut Rt, original: Value, points: &[u32]) -> PyResult<f64> {
    match float::parse(rt, original, points) {
        Err(_) if rt.catch(Exc::ValueError) => malformed(rt),
        result => result,
    }
}
fn malformed<T>(rt: &mut Rt) -> PyResult<T> {
    Err(rt.raise(Exc::ValueError, "complex() arg is a malformed string"))
}
fn receiver(rt: &Rt, this: Value) -> (f64, f64) {
    parts(rt, this).expect("complex receiver")
}
fn repr_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (a, b) = receiver(rt, this);
    repr(rt, a, b)
}
fn hash_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (a, b) = receiver(rt, this);
    int::from_i64(rt, hash(a, b))
}
fn bool_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (a, b) = receiver(rt, this);
    Ok(Value::from_bool(a != 0.0 || b != 0.0))
}
fn identity(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (a, b) = receiver(rt, this);
    if rt.is_exact(this, BuiltinType::Complex) {
        Ok(this)
    } else {
        new(rt, a, b)
    }
}
fn neg(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (a, b) = receiver(rt, this);
    new(rt, -a, -b)
}
fn conjugate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (a, b) = receiver(rt, this);
    new(rt, a, -b)
}
fn abs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (a, b) = receiver(rt, this);
    let result = a.hypot(b);
    if result.is_infinite() && a.is_finite() && b.is_finite() {
        return Err(rt.raise(Exc::OverflowError, "absolute value too large"));
    }
    Ok(Value::from_f64(result))
}
fn real(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_f64(receiver(rt, this).0))
}
fn imag(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_f64(receiver(rt, this).1))
}
fn format_method(rt: &mut Rt, this: Value, spec: Value) -> PyResult<Value> {
    let Some(spec) = Gc::<Str>::downcast(spec) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "__format__() argument must be str, not {}",
                rt.arg_type_name(spec)
            ),
        ));
    };
    // An empty spec is `str(self)`, honouring a subclass's `__str__`/`__repr__`.
    if string::len(spec) == 0 && !rt.is_exact(this, BuiltinType::Complex) {
        return crate::repr::to_str(rt, this);
    }
    let (real, imag) = receiver(rt, this);
    formatting::format_complex(rt, real, imag, spec)
}
fn from_number(rt: &mut Rt, cls: Value, arg: Value) -> PyResult<Value> {
    let cls = Gc::<Type>::downcast(cls).expect("class receiver");
    if cls == rt.ty(BuiltinType::Complex) && rt.is_exact(arg, BuiltinType::Complex) {
        return Ok(arg);
    }
    let number = protocol_value(rt, arg)?;
    let result = new(rt, number.0, number.1)?;
    if cls == rt.ty(BuiltinType::Complex) {
        Ok(result)
    } else {
        let cls = cls.value(rt);
        call::call(rt, cls, &[result], Value::NONE)
    }
}

fn operand(rt: &mut Rt, arg: Value) -> PyResult<Option<(f64, f64)>> {
    if let Some(parts) = parts(rt, arg) {
        return Ok(Some(parts));
    }
    if let Some(number) = float::value(rt, arg) {
        return Ok(Some((number, 0.0)));
    }
    if arg.is_int_or_bool() || Gc::<int::BigInt>::downcast(arg).is_some() {
        return int::to_f64(rt, arg).map(|n| Some((n, 0.0)));
    }
    Ok(None)
}

fn mixed_binary(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    let Some(x) = operand(rt, a)? else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    let Some(y) = operand(rt, b)? else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    if op == BinOp::Pow || (parts(rt, a).is_some() && parts(rt, b).is_some()) {
        return binary(rt, op, x, y);
    }
    // CPython's real/complex kernels avoid introducing extra signed-zero or NaN terms.
    let result = if parts(rt, a).is_some() {
        match op {
            BinOp::Add => (x.0 + y.0, x.1),
            BinOp::Sub => (x.0 - y.0, x.1),
            BinOp::Mul => (x.0 * y.0, x.1 * y.0),
            BinOp::TrueDiv => {
                if y.0 == 0.0 {
                    return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
                }
                (x.0 / y.0, x.1 / y.0)
            }
            _ => unreachable!("complex numeric method"),
        }
    } else {
        match op {
            BinOp::Add => (y.0 + x.0, y.1),
            BinOp::Sub => (x.0 - y.0, -y.1),
            BinOp::Mul => (y.0 * x.0, y.1 * x.0),
            BinOp::TrueDiv => {
                if y.0 == 0.0 && y.1 == 0.0 {
                    return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
                }
                let mut result = if y.0.abs() >= y.1.abs() {
                    let ratio = y.1 / y.0;
                    let denominator = y.0 + y.1 * ratio;
                    (x.0 / denominator, (-x.0 * ratio) / denominator)
                } else if y.1.abs() >= y.0.abs() {
                    let ratio = y.0 / y.1;
                    let denominator = y.0 * ratio + y.1;
                    ((x.0 * ratio) / denominator, -x.0 / denominator)
                } else {
                    (f64::NAN, f64::NAN)
                };
                if result.0.is_nan()
                    && result.1.is_nan()
                    && x.0.is_finite()
                    && (y.0.is_infinite() || y.1.is_infinite())
                {
                    result = (
                        0.0 * (x.0 * boxed_infinity(y.0)),
                        0.0 * (-x.0 * boxed_infinity(y.1)),
                    );
                }
                result
            }
            _ => unreachable!("complex numeric method"),
        }
    };
    new(rt, result.0, result.1)
}
macro_rules! binary_methods {
    ($(($forward:ident, $reflected:ident, $op:ident)),* $(,)?) => { $(
        fn $forward(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> { mixed_binary(rt, BinOp::$op, this, other) }
        fn $reflected(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> { mixed_binary(rt, BinOp::$op, other, this) }
    )* };
}
binary_methods! { (add, radd, Add), (sub, rsub, Sub), (mul, rmul, Mul), (truediv, rtruediv, TrueDiv) }
fn pow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(other) = operand(rt, args[0])? else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    if args.len() == 2 && !args[1].is_none() {
        return Err(rt.raise(Exc::ValueError, "complex modulo"));
    }
    let this = receiver(rt, this);
    binary(rt, BinOp::Pow, this, other)
}
fn rpow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(other) = operand(rt, args[0])? else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    if args.len() == 2 && !args[1].is_none() {
        return Err(rt.raise(Exc::ValueError, "complex modulo"));
    }
    let this = receiver(rt, this);
    binary(rt, BinOp::Pow, other, this)
}
fn compare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    let a = receiver(rt, this);
    let equal = if let Some(b) = parts(rt, other) {
        a.0 == b.0 && a.1 == b.1
    } else if let Some(b) = float::value(rt, other) {
        a.1 == 0.0 && a.0 == b
    } else if other.is_int_or_bool() || Gc::<int::BigInt>::downcast(other).is_some() {
        let other = int::to_exact(rt, other)?;
        a.1 == 0.0 && numeric::compare(Value::from_f64(a.0), other, RichOp::Eq)
    } else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    Ok(Value::from_bool(equal == (op == RichOp::Eq)))
}
fn eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Eq)
}
fn ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Ne)
}
const fn unordered(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

fn getnewargs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (real, imag) = receiver(rt, this);
    crate::tuple::from_slice(rt, &[Value::from_f64(real), Value::from_f64(imag)])
}

static COMPLEX_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(complex_new)),
    MethodDef::class_method("from_number", NativeFn::OneArg(from_number)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr_method)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash_method)),
    MethodDef::method("__getnewargs__", NativeFn::NoArgs(getnewargs)),
    MethodDef::method("__bool__", NativeFn::NoArgs(bool_method)),
    MethodDef::method("__complex__", NativeFn::NoArgs(identity)),
    MethodDef::method("__pos__", NativeFn::NoArgs(identity)),
    MethodDef::method("__neg__", NativeFn::NoArgs(neg)),
    MethodDef::method("__abs__", NativeFn::NoArgs(abs)),
    MethodDef::method("__format__", NativeFn::OneArg(format_method)),
    MethodDef::method("conjugate", NativeFn::NoArgs(conjugate)),
    MethodDef::getter("real", real).as_member(),
    MethodDef::getter("imag", imag).as_member(),
    MethodDef::method("__add__", NativeFn::OneArg(add)),
    MethodDef::method("__radd__", NativeFn::OneArg(radd)),
    MethodDef::method("__sub__", NativeFn::OneArg(sub)),
    MethodDef::method("__rsub__", NativeFn::OneArg(rsub)),
    MethodDef::method("__mul__", NativeFn::OneArg(mul)),
    MethodDef::method("__rmul__", NativeFn::OneArg(rmul)),
    MethodDef::method("__truediv__", NativeFn::OneArg(truediv)),
    MethodDef::method("__rtruediv__", NativeFn::OneArg(rtruediv)),
    MethodDef::method(
        "__pow__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: pow,
        },
    ),
    MethodDef::method(
        "__rpow__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: rpow,
        },
    ),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)),
];
