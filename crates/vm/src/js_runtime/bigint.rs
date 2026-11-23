//! JavaScript's distinct integer primitive, backed by the exact Python integer engine.

use abi::Value;
use compiler::opflags::*;
use gc::Tracer;
use num_bigint::BigInt;
use objects::compare::RichOp;
use objects::dict::Dict;
use objects::native::{self, NativeObject};
use objects::number::{BinOp, UnaryOp};
use objects::string::Str;
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, int, numeric, typeops,
};

use super::ops_helpers::{is_js_space, js_to_number, number_to_text, to_primitive};
use super::{
    arg, int_value, new_str, put, range_error, registered, rust_text, syntax_error, type_error,
    type_rt, vm_of,
};
use super::JS_BIGINT_TYPE;
const MAX_BITS: u64 = 1 << 30;

struct Exact(Value);

// SAFETY: the immutable payload owns one traced Python integer.
unsafe impl NativeObject for Exact {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.0);
    }
}

/// Extracts the Python integer backing a JS BigInt; other values are not BigInts.
#[inline]
pub(super) fn integer(value: Value) -> Option<Value> {
    native::get::<Exact>(&value).map(|exact| exact.0)
}

/// Wraps an already exact Python integer as a distinct JavaScript primitive.
pub(super) fn from_int(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let ty = registered(rt, &JS_BIGINT_TYPE)?;
    native::alloc(rt, ty, Exact(value))
}

pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "BigInt",
            module: "js",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: METHODS,
        },
        &[rt.ty(BuiltinType::Object)],
    )?;
    vm_of(rt).register_type(&JS_BIGINT_TYPE, ty);
    let constructor = ty.value(rt);
    put(rt, super::type_namespace(ty), "prototype", constructor)?;
    put(rt, globals, "BigInt", constructor)
}

pub(super) fn is_constructor(rt: &Rt, ctor: Value) -> bool {
    Gc::<objects::typeobj::Type>::downcast(ctor).is_some_and(|ty| type_rt(rt, &JS_BIGINT_TYPE) == Some(ty))
}

fn integer_this(rt: &mut Rt, this: Value) -> PyResult<Value> {
    integer(this).ok_or_else(|| type_error(rt, "BigInt method requires a BigInt receiver"))
}

fn parse(text: &str) -> Option<BigInt> {
    let text = text.trim_matches(is_js_space);
    if text.is_empty() {
        return Some(BigInt::ZERO);
    }
    let (digits, radix) = match text.as_bytes() {
        [b'0', b'x' | b'X', ..] => (&text[2..], 16),
        [b'0', b'o' | b'O', ..] => (&text[2..], 8),
        [b'0', b'b' | b'B', ..] => (&text[2..], 2),
        _ => (text, 10),
    };
    let unsigned = if radix == 10 {
        digits.strip_prefix(['+', '-']).unwrap_or(digits)
    } else {
        digits
    };
    if unsigned.is_empty() || !unsigned.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    BigInt::parse_bytes(digits.as_bytes(), radix)
}

fn parse_string(rt: &mut Rt, value: Gc<Str>) -> PyResult<Option<Value>> {
    parse(&rust_text(value))
        .map(|value| int::from_big(rt, value))
        .transpose()
}

fn convert(rt: &mut Rt, value: Value, allow_number: bool) -> PyResult<Value> {
    let value = to_primitive(rt, value, super::ops_helpers::PrimitiveHint::Number)?;
    if let Some(n) = integer(value) {
        return Ok(n);
    }
    if value.is_bool() {
        return Ok(int_value(i64::from(value.as_bool())));
    }
    if let Some(text) = Gc::<Str>::exact(value) {
        return parse_string(rt, text)?.ok_or_else(|| {
            syntax_error(
                rt,
                format_args!("Cannot convert {} to a BigInt", rust_text(text)),
            )
        });
    }
    if allow_number {
        if value.is_int() || value.is_bigint() {
            return Ok(value);
        }
        if value.is_float() {
            let number = value.as_f64();
            if number.is_finite() && number.fract() == 0.0 {
                return int::from_big(rt, int::truncated_float(number));
            }
            return Err(range_error(
                rt,
                format_args!(
                    "The number {} cannot be converted to a BigInt because it is not an integer",
                    number_to_text(number)
                ),
            ));
        }
    }
    Err(type_error(rt, "Cannot convert value to a BigInt"))
}

fn construct(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    if integer(value).is_some() {
        return Ok(value);
    }
    let n = convert(rt, value, true)?;
    from_int(rt, n)
}

pub(super) fn to_f64(rt: &mut Rt, n: Value) -> f64 {
    match int::to_f64(rt, n) {
        Ok(value) => value,
        Err(_) => {
            rt.clear_exception();
            if int::is_negative(n) {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }
        }
    }
}

fn repr(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let n = integer_this(rt, value)?;
    new_str(rt, &int::decimal_text(n))
}

fn to_string(rt: &mut Rt, value: Value, args: &[Value]) -> PyResult<Value> {
    let n = integer_this(rt, value)?;
    let radix = match arg(args, 0) {
        value if value.is_undefined() => 10,
        value => {
            let radix = js_to_number(rt, value)?.trunc();
            if !(2.0..=36.0).contains(&radix) {
                return Err(range_error(rt, "toString() radix must be between 2 and 36"));
            }
            radix as u32
        }
    };
    let text = if radix == 10 {
        int::decimal_text(n)
    } else {
        int::with_big(n, |n| n.to_str_radix(radix))
    };
    new_str(rt, &text)
}

fn value_of(rt: &mut Rt, value: Value) -> PyResult<Value> {
    integer_this(rt, value)?;
    Ok(value)
}

fn truth(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let n = integer_this(rt, value)?;
    Ok(Value::from_bool(!is_zero(n)))
}

fn hash(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let n = integer_this(rt, value)?;
    int::from_i64(rt, int::hash(n))
}

fn eq(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    let x = integer_this(rt, a)?;
    Ok(Value::from_bool(
        integer(b).is_some_and(|y| numeric::compare(x, y, RichOp::Eq)),
    ))
}

pub(super) fn is_zero(n: Value) -> bool {
    n.is_int() && n.as_int() == 0
}

pub(super) fn compare(rt: &mut Rt, a: Value, b: Value, op: RichOp) -> PyResult<Option<bool>> {
    let (x, y) = match (integer(a), integer(b)) {
        (Some(x), Some(y)) => (Some(x), Some(y)),
        (Some(x), None) => (Some(x), compare_operand(rt, b)?),
        (None, Some(y)) => (compare_operand(rt, a)?, Some(y)),
        (None, None) => unreachable!("at least one BigInt operand"),
    };
    Ok(x.zip(y).map(|(x, y)| numeric::compare(x, y, op)))
}

fn compare_operand(rt: &mut Rt, value: Value) -> PyResult<Option<Value>> {
    if let Some(text) = Gc::<Str>::exact(value) {
        return parse_string(rt, text);
    }
    if value.is_int() || value.is_bigint() || value.is_bool() {
        return Ok(Some(value));
    }
    let n = js_to_number(rt, value)?;
    Ok((!n.is_nan()).then_some(Value::from_f64(n)))
}

pub(super) fn arithmetic(
    rt: &mut Rt,
    op: u32,
    a: Option<Value>,
    b: Option<Value>,
) -> PyResult<Value> {
    let (Some(a), Some(b)) = (a, b) else {
        return Err(type_error(
            rt,
            "Cannot mix BigInt and other types, use explicit conversions",
        ));
    };
    let n = match op {
        JS_OP_ADD => numeric::binary(rt, BinOp::Add, a, b)?,
        JS_OP_SUB => numeric::binary(rt, BinOp::Sub, a, b)?,
        JS_OP_MUL => numeric::binary(rt, BinOp::Mul, a, b)?,
        JS_OP_BITAND => numeric::binary(rt, BinOp::And, a, b)?,
        JS_OP_BITOR => numeric::binary(rt, BinOp::Or, a, b)?,
        JS_OP_BITXOR => numeric::binary(rt, BinOp::Xor, a, b)?,
        JS_OP_DIV | JS_OP_MOD => divmod(rt, op, a, b)?,
        JS_OP_POW => {
            if int::is_negative(b) {
                return Err(range_error(rt, "Exponent must be positive"));
            }
            if int::magnitude_bits(a) > 1
                && int::to_i64(b)
                    .and_then(|exp| int::magnitude_bits(a).checked_mul(exp as u64))
                    .is_none_or(|bits| bits > MAX_BITS)
            {
                return Err(range_error(rt, "Maximum BigInt size exceeded"));
            }
            numeric::binary(rt, BinOp::Pow, a, b)?
        }
        JS_OP_SHL | JS_OP_SHR => shift(rt, a, b, (op == JS_OP_SHL) != int::is_negative(b))?,
        JS_OP_USHR => {
            return Err(type_error(
                rt,
                "BigInts have no unsigned right shift; use >> instead",
            ));
        }
        _ => unreachable!("non-arithmetic operation"),
    };
    from_int(rt, n)
}

fn divmod(rt: &mut Rt, op: u32, a: Value, b: Value) -> PyResult<Value> {
    if is_zero(b) {
        return Err(range_error(rt, "Division by zero"));
    }
    if let (Some(a), Some(b)) = (int::small(a), int::small(b)) {
        let n = if op == JS_OP_DIV {
            a.checked_div(b)
        } else {
            a.checked_rem(b)
        };
        if let Some(n) = n {
            return int::from_i128(rt, n);
        }
    }
    int::with_big(a, |a| {
        int::with_big(b, |b| {
            int::from_big(rt, if op == JS_OP_DIV { a / b } else { a % b })
        })
    })
}

fn shift(rt: &mut Rt, a: Value, b: Value, left: bool) -> PyResult<Value> {
    if is_zero(a) {
        return Ok(a);
    }
    let amount = int::to_i64(b).map_or(u64::MAX, i64::unsigned_abs);
    if !left && amount >= int::magnitude_bits(a) {
        return Ok(int_value(if int::is_negative(a) { -1 } else { 0 }));
    }
    if amount > MAX_BITS || (left && amount + int::magnitude_bits(a) > MAX_BITS) {
        return Err(range_error(rt, "Maximum BigInt size exceeded"));
    }
    numeric::binary(
        rt,
        if left { BinOp::LShift } else { BinOp::RShift },
        a,
        int_value(amount as i64),
    )
}

pub(super) fn unary(rt: &mut Rt, op: UnaryOp, n: Value) -> PyResult<Value> {
    let n = numeric::unary(rt, op, n)?;
    from_int(rt, n)
}

fn wrap(rt: &mut Rt, args: &[Value], signed: bool) -> PyResult<Value> {
    let bits = js_to_number(rt, arg(args, 0))?;
    let bits = if bits.is_nan() { 0.0 } else { bits.trunc() };
    if !(0.0..=9_007_199_254_740_991.0).contains(&bits) {
        return Err(range_error(rt, "Invalid BigInt width"));
    }
    let n = convert(rt, arg(args, 1), false)?;
    let bits = bits as u64;
    if bits == 0 || is_zero(n) {
        return from_int(rt, int_value(0));
    }
    if bits > int::magnitude_bits(n) && (signed || !int::is_negative(n)) {
        return from_int(rt, n);
    }
    if bits > MAX_BITS {
        return Err(range_error(rt, "Maximum BigInt size exceeded"));
    }
    let result = int::with_big(n, |n| {
        let modulus = BigInt::from(1u8) << bits;
        let mask = &modulus - 1u8;
        let result = n & mask;
        if signed && result.bit(bits - 1) {
            result - modulus
        } else {
            result
        }
    });
    let result = int::from_big(rt, result)?;
    from_int(rt, result)
}

fn as_int_n(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    wrap(rt, args, true)
}

fn as_uint_n(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    wrap(rt, args, false)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: construct,
    }),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr)),
    MethodDef::method("__int__", NativeFn::NoArgs(integer_this)),
    MethodDef::method("__index__", NativeFn::NoArgs(integer_this)),
    MethodDef::method("__bool__", NativeFn::NoArgs(truth)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("valueOf", NativeFn::NoArgs(value_of)),
    MethodDef::method(
        "toString",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: to_string,
        },
    ),
    MethodDef::static_method(
        "asIntN",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: as_int_n,
        },
    ),
    MethodDef::static_method(
        "asUintN",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: as_uint_n,
        },
    ),
];
