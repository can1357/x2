//! JavaScript's distinct integer primitive, backed by the exact Python integer engine.
//!
//! `BigInt.prototype` is an ordinary object (stored under [`JS_BIGINT_PROTO_KEY`]) whose
//! native methods take `this` first ([`objects::MethodDef::js_receiver`]); the native type keeps the constructor,
//! the statics and the Python protocol.

use abi::Value;
use compiler::opflags::*;
use num_bigint::BigInt;
use objects::compare::RichOp;
use objects::dict::{self, Dict};
use objects::number::{BinOp, UnaryOp};
use objects::string::Str;
use objects::{
    BuiltinType, Gc, LeafArg, MethodDef, NativeFn, PyResult, Rt, SigEffects, Type, TypeFlags, int,
    numeric, typeops,
};

use super::ops_helpers::{is_js_space, js_to_number, to_primitive};
use super::{
    add_natives, arg, int_value, js_receivers, new_str, put, range_error, registered, rust_text,
    syntax_error, type_error, type_rt, vm_of,
};
use super::JS_BIGINT_TYPE;
use crate::registry::StateKey;

const MAX_BITS: u64 = 1 << 30;

/// `BigInt.prototype`.
pub(super) static JS_BIGINT_PROTO_KEY: StateKey = StateKey::new("js.BigInt.prototype");

/// Integer-kernel operand of a JS BigInt. Normalize immediate-range operands: the fast
/// comparison and machine-word kernels rely on these being unboxed. Larger operands keep
/// the original (distinctly typed) GC object rooted throughout the operation.
#[inline(always)]
pub(super) fn integer(value: Value) -> Option<Value> {
    let object = int::js_object(value)?;
    Some(kernel_operand(value, object.inline()))
}

/// [`integer`] of a value known to be a JS BigInt.
#[inline(always)]
fn kernel_operand(value: Value, inline: Option<i128>) -> Value {
    if let Some(wide) = inline
        && let Ok(word) = i64::try_from(wide)
        && let Some(small) = Value::int(word)
    {
        small
    } else {
        value
    }
}

fn output(rt: &mut Rt) -> PyResult<int::Output> {
    Ok(int::Output::Js(registered(rt, &JS_BIGINT_TYPE)?))
}

/// Converts an integer into the interpreter's distinct JavaScript primitive.
pub(super) fn from_int(rt: &mut Rt, value: Value) -> PyResult<Value> {
    output(rt)?.convert(rt, value)
}

/// Packs an integer into a JS BigInt without an intermediate Python int.
#[inline]
pub(super) fn from_i128(rt: &mut Rt, value: i128) -> PyResult<Value> {
    output(rt)?.word(rt, value)
}

pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "BigInt",
            module: "js",
            doc: None,
            layout: rt.ty(BuiltinType::Int).layout(),
            flags: TypeFlags::NONE,
            methods: METHODS,
        },
        &[rt.ty(BuiltinType::Object)],
    )?;
    vm_of(rt).register_type(&JS_BIGINT_TYPE, ty);
    let constructor = ty.value(rt);
    let proto = dict::new(rt)?;
    let storage = Gc::<Dict>::exact(proto).expect("fresh dict");
    add_natives(rt, storage, PROTO_METHODS)?;
    put(rt, storage, "constructor", constructor)?;
    put(rt, super::type_namespace(ty), "prototype", proto)?;
    vm_of(rt).set_state(&JS_BIGINT_PROTO_KEY, proto);
    put(rt, globals, "BigInt", constructor)
}

/// `BigInt.prototype`, where property lookups on BigInt values start.
pub(super) fn prototype(rt: &Rt) -> Value {
    super::state_rt(rt, &JS_BIGINT_PROTO_KEY)
}

pub(super) fn is_constructor(rt: &Rt, ctor: Value) -> bool {
    Gc::<objects::typeobj::Type>::downcast(ctor).is_some_and(|ty| type_rt(rt, &JS_BIGINT_TYPE) == Some(ty))
}

fn integer_this(rt: &mut Rt, this: Value) -> PyResult<Value> {
    integer(this).ok_or_else(|| type_error(rt, "BigInt method requires a BigInt receiver"))
}

/// JSC's `TypeError` text for `ToNumber` of a BigInt (unary `+`, `Math` functions, `*` with
/// a Number).
pub(super) const TO_NUMBER: &str = "Conversion from 'BigInt' to 'number' is not allowed.";
/// JSC's `TypeError` text for `ToBigInt` of `undefined`, `null`, a Symbol or a Number.
pub(super) const TO_BIGINT_TYPE: &str = "Invalid argument type in ToBigInt operation";
/// JSC's `SyntaxError` text for `ToBigInt` of a string that is no BigInt literal.
pub(super) const TO_BIGINT_SYNTAX: &str = "Failed to parse String to BigInt";
/// JSC's `TypeError` text for a non-BigInt `this` of a `BigInt.prototype` method.
const THIS_BIGINT: &str = "'this' value must be a BigInt or BigIntObject";

/// JSC's `TypeError` text for the binary operation `op` between a BigInt and another type.
pub(super) fn mixed_operands(op: u32) -> &'static str {
    match op {
        JS_OP_ADD => "Invalid mix of BigInt and other type in addition.",
        JS_OP_SUB => "Invalid mix of BigInt and other type in subtraction.",
        JS_OP_DIV => "Invalid mix of BigInt and other type in division.",
        JS_OP_MOD => "Invalid mix of BigInt and other type in remainder.",
        JS_OP_POW => "Invalid mix of BigInt and other type in exponentiation.",
        JS_OP_SHL => "Invalid mix of BigInt and other type in left shift operation.",
        JS_OP_SHR => "Invalid mix of BigInt and other type in signed right shift operation.",
        JS_OP_USHR => NO_UNSIGNED_SHIFT,
        JS_OP_BITAND => "Invalid mix of BigInt and other type in bitwise 'and' operation.",
        JS_OP_BITOR => "Invalid mix of BigInt and other type in bitwise 'or' operation.",
        JS_OP_BITXOR => "Invalid mix of BigInt and other type in bitwise 'xor' operation.",
        // JSC converts both operands of `*` to numbers first.
        _ => TO_NUMBER,
    }
}

/// JSC's `TypeError` text for `>>>` with a BigInt operand.
const NO_UNSIGNED_SHIFT: &str = "BigInt does not support >>> operator";

/// `thisBigIntValue` of a `BigInt.prototype` method.
fn this_bigint(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if integer(this).is_some() {
        return Ok(this);
    }
    super::globals::bigint_object_data(rt, this).ok_or_else(|| type_error(rt, THIS_BIGINT))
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
    int::parse_integer(digits.as_bytes(), radix)
}

/// `StringToBigInt`: the integer-kernel operand (see [`integer`]) of `value`, made in `out`'s
/// representation, or `None` for no BigInt literal.
/// Latin-1 text is read in place; the radix prefixes pack their digits straight into limbs.
fn parse_string(rt: &mut Rt, value: Gc<Str>, out: int::Output) -> PyResult<Option<Value>> {
    let Some(units) = objects::string::narrow_units(&value) else {
        return parse(&rust_text(value))
            .map(|value| out.big(rt, value).map(|n| integer(n).unwrap_or(n)))
            .transpose();
    };
    let space = |c: &u8| is_js_space(char::from(*c));
    let start = units.iter().position(|c| !space(c)).unwrap_or(units.len());
    let end = units.iter().rposition(|c| !space(c)).map_or(start, |last| last + 1);
    let text = &units[start..end];
    let radix = match text {
        [b'0', b'x' | b'X', ..] => 16,
        [b'0', b'o' | b'O', ..] => 8,
        [b'0', b'b' | b'B', ..] => 2,
        // Decimal digits and signs are ASCII: other Latin-1 text is no literal.
        _ if text.is_ascii() => {
            let text = core::str::from_utf8(text).expect("ASCII");
            return parse(text)
                .map(|value| out.big(rt, value).map(|n| integer(n).unwrap_or(n)))
                .transpose();
        }
        _ => return Ok(None),
    };
    let Some(n) = out.from_pow2_digits(rt, &text[2..], radix) else {
        return Ok(None);
    };
    let n = n?;
    Ok(Some(integer(n).unwrap_or(n)))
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
        let out = output(rt)?;
        return parse_string(rt, text, out)?.ok_or_else(|| syntax_error(rt, TO_BIGINT_SYNTAX));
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
            return Err(range_error(rt, "Not an integer"));
        }
    }
    Err(type_error(rt, TO_BIGINT_TYPE))
}

/// `ToBigInt`: preserve an existing BigInt and reject Numbers.
pub(super) fn to_bigint(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if integer(value).is_some() {
        return Ok(value);
    }
    let n = convert(rt, value, false)?;
    from_int(rt, n)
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

fn python_integer(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let n = integer_this(rt, value)?;
    int::Output::Python.convert(rt, n)
}

fn repr(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let n = integer_this(rt, value)?;
    new_str(rt, &int::decimal_text(n))
}

/// `BigInt.prototype.toString(radix)`.
fn to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = this_bigint(rt, args[0])?;
    let n = integer(this).expect("thisBigIntValue returns a BigInt");
    let radix = match arg(args, 1) {
        value if value.is_undefined() => 10,
        value => {
            let radix = js_to_number(rt, value)?.trunc();
            if !(2.0..=36.0).contains(&radix) {
                return Err(range_error(
                    rt,
                    "toString() radix argument must be between 2 and 36",
                ));
            }
            radix as u32
        }
    };
    int::radix_string(rt, n, radix)
}

/// `BigInt.prototype.toLocaleString(locales, options)`: JSC's `bigIntProtoFuncToLocaleString`,
/// formatting with an `Intl.NumberFormat` (the cached one of the last locale string when only
/// a locale string is given).
fn to_locale_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = this_bigint(rt, args[0])?;
    super::intl::call_export(rt, "internal:intl/number-format", "bigIntToLocaleString", &[this, arg(args, 1), arg(args, 2)])
}

/// `BigInt.prototype.valueOf`.
fn value_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    this_bigint(rt, args[0])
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

/// Exact JavaScript comparisons between BigInts, or a BigInt and a Number or boolean.
/// Returns `None` for operands that need coercion or when neither operand is a BigInt.
pub fn js_bigint_compare(op: u32, a: Value, b: Value) -> Option<bool> {
    let (x, y) = (integer(a), integer(b));
    let primitive_number = |v: Value| v.is_int_or_bool() || v.is_float();
    match (x, y) {
        (Some(_), Some(_)) => {}
        (Some(_), None) if primitive_number(b) => {
            if matches!(op, JS_OP_SEQ | JS_OP_SNE) {
                return Some(op == JS_OP_SNE);
            }
        }
        (None, Some(_)) if primitive_number(a) => {
            if matches!(op, JS_OP_SEQ | JS_OP_SNE) {
                return Some(op == JS_OP_SNE);
            }
        }
        _ => return None,
    }
    let cmp = match op {
        JS_OP_SEQ | JS_OP_AEQ => RichOp::Eq,
        JS_OP_SNE | JS_OP_ANE => RichOp::Ne,
        JS_OP_LT => RichOp::Lt,
        JS_OP_LE => RichOp::Le,
        JS_OP_GT => RichOp::Gt,
        JS_OP_GE => RichOp::Ge,
        _ => return None,
    };
    Some(numeric::compare(x.unwrap_or(a), y.unwrap_or(b), cmp))
}

#[inline(always)]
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
        return parse_string(rt, text, int::Output::Python);
    }
    if value.is_int() || value.is_bigint() || value.is_bool() {
        return Ok(Some(value));
    }
    let n = js_to_number(rt, value)?;
    Ok((!n.is_nan()).then_some(Value::from_f64(n)))
}

/// Whether both operands have integer storage: the interpreter's inline test ahead of the
/// out-of-line [`js_bigint_operator`], which other operand types never pay for.
#[inline(always)]
pub fn js_heap_integers(a: Value, b: Value) -> bool {
    a.is_obj() && Gc::<int::BigInt>::downcast(a).is_some() && b.is_obj() && Gc::<int::BigInt>::downcast(b).is_some()
}

/// The binary operator `op` (a `JS_OP_*`) of two JS `BigInt`s; `None` unless both are.
///
/// The interpreter's binary slow path takes it before `js_binop_slow`'s tests for Python
/// operands, which `BigInt`s never are. Machine-word payloads compute in place; everything else runs [`try_binary`]'s
/// kernels or the exact comparison; `in`, `instanceof` and key preparation return `None`.
#[inline(never)]
pub fn js_bigint_operator(rt: &mut Rt, op: u32, a: Value, b: Value) -> Option<PyResult<Value>> {
    let left = int::js_object(a)?;
    let right = int::js_object(b)?;
    let small = left.inline().zip(right.inline());
    let Some(kernel_op) = js_bigint_binop(op) else {
        if op == JS_OP_USHR {
            return Some(Err(type_error(rt, NO_UNSIGNED_SHIFT)));
        }
        let holds = if let Some((x, y)) = small {
            match op {
                JS_OP_SEQ | JS_OP_AEQ => x == y,
                JS_OP_SNE | JS_OP_ANE => x != y,
                JS_OP_LT => x < y,
                JS_OP_LE => x <= y,
                JS_OP_GT => x > y,
                JS_OP_GE => x >= y,
                _ => return None,
            }
        } else {
            js_bigint_compare(op, a, b)?
        };
        return Some(Ok(Value::from_bool(holds)));
    };
    if let Some((x, y)) = small
        && let Some(result) = numeric::js_small_op(rt, left.ty(), kernel_op, x, y)
    {
        return Some(result);
    }
    Some(boxed_kernel(rt, kernel_op, (a, left), (b, right)))
}

/// Uses the exact operands' storage and type, without another registry lookup or coercion.
#[inline(always)]
pub(super) fn try_binary(rt: &mut Rt, op: u32, a: Value, b: Value) -> Option<PyResult<Value>> {
    let left = int::js_object(a)?;
    let right = int::js_object(b)?;
    Some(match js_bigint_binop(op) {
        Some(op) => boxed_kernel(rt, op, (a, left), (b, right)),
        None => arithmetic_typed(rt, left.ty(), op, a, b),
    })
}

pub(super) fn arithmetic(
    rt: &mut Rt,
    op: u32,
    a: Option<Value>,
    b: Option<Value>,
) -> PyResult<Value> {
    let (Some(a), Some(b)) = (a, b) else {
        return Err(type_error(rt, mixed_operands(op)));
    };
    let ty = registered(rt, &JS_BIGINT_TYPE)?;
    arithmetic_typed(rt, ty, op, a, b)
}

fn arithmetic_typed(rt: &mut Rt, ty: Gc<Type>, op: u32, a: Value, b: Value) -> PyResult<Value> {
    match js_bigint_binop(op) {
        Some(op) => kernel(rt, ty, op, a, b),
        None if op == JS_OP_USHR => Err(type_error(rt, NO_UNSIGNED_SHIFT)),
        None => unreachable!("non-arithmetic operation"),
    }
}

/// The integer operator of the arithmetic, bitwise or shift `JS_OP_*` `op` on BigInts (`/`
/// is the kernel's truncating `FloorDiv`); `None` for `>>>` and other operators.
pub fn js_bigint_binop(op: u32) -> Option<BinOp> {
    Some(match op {
        JS_OP_ADD => BinOp::Add,
        JS_OP_SUB => BinOp::Sub,
        JS_OP_MUL => BinOp::Mul,
        JS_OP_DIV => BinOp::FloorDiv,
        JS_OP_MOD => BinOp::Mod,
        JS_OP_POW => BinOp::Pow,
        JS_OP_BITAND => BinOp::And,
        JS_OP_BITOR => BinOp::Or,
        JS_OP_BITXOR => BinOp::Xor,
        JS_OP_SHL => BinOp::LShift,
        JS_OP_SHR => BinOp::RShift,
        _ => return None,
    })
}

/// # Safety
/// `value` is a live JS BigInt of its registered native class.
#[inline(always)]
unsafe fn guarded_object(value: Value) -> Gc<int::BigInt> {
    debug_assert!(int::js_object(value).is_some());
    // SAFETY: the type guard proves this is a non-null, integer-family object.
    unsafe { Gc::from_header(core::ptr::NonNull::new_unchecked(value.as_ptr::<abi::GcHeader>())) }
}

/// `a op b` of two values a trace has guarded to be JS BigInts (its `js_bigint_binary`
/// helper; `op` from [`js_bigint_binop`]): no operand checks beyond the operator's own
/// (`RangeError`s for a zero divisor, a negative exponent and results past the size limit).
///
/// # Safety
/// Both inputs are live JS BigInts of the registered class.
#[inline(always)]
pub unsafe fn js_bigint_binary(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    // SAFETY: caller contract.
    let (left, right) = unsafe { (guarded_object(a), guarded_object(b)) };
    boxed_kernel(rt, op, (a, left), (b, right))
}

/// Square of a guarded JS BigInt for an exact literal or guarded `2n` exponent.
/// Only external digits can approach the JS engine's exponentiation size limit.
///
/// # Safety
/// `a` is a live JS BigInt of the registered class.
#[inline]
pub unsafe fn js_bigint_square(rt: &mut Rt, a: Value) -> PyResult<Value> {
    // SAFETY: caller contract.
    square(rt, a, unsafe { guarded_object(a) })
}

#[inline]
fn square(rt: &mut Rt, a: Value, object: Gc<int::BigInt>) -> PyResult<Value> {
    if object.header().aux() == int::WIDE && int::magnitude_bits(a) > MAX_BITS / 2 {
        return Err(range_error(rt, "Maximum BigInt size exceeded"));
    }
    numeric::js_square(rt, object)
}

#[inline(always)]
fn boxed_kernel(
    rt: &mut Rt, op: BinOp, (a, left): (Value, Gc<int::BigInt>), (b, right): (Value, Gc<int::BigInt>),
) -> PyResult<Value> {
    let y = right.inline();
    if op == BinOp::Pow && y == Some(2) {
        return square(rt, a, left);
    }
    let x = left.inline();
    let medium = match (x, y) {
        (None, None) => numeric::js_magnitude_arithmetic(rt, op, left, right),
        (Some(n), None) if op == BinOp::Mul => numeric::js_scale_magnitude(rt, right, n),
        (None, Some(n)) if op == BinOp::Mul => numeric::js_scale_magnitude(rt, left, n),
        _ => None,
    };
    if let Some(result) = medium {
        return result;
    }
    kernel(rt, left.ty(), op, kernel_operand(a, x), kernel_operand(b, y))
}

/// `a op b` of BigInt kernel operands ([`integer`]) with results of type `ty`.
#[inline]
fn kernel(rt: &mut Rt, ty: Gc<Type>, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    match op {
        BinOp::FloorDiv | BinOp::Mod if is_zero(b) => Err(range_error(rt, "0 is an invalid divisor value.")),
        BinOp::Pow => {
            if int::is_negative(b) {
                return Err(range_error(rt, "Negative exponent is not allowed"));
            }
            let bits = int::magnitude_bits(a);
            if bits > 1
                && int::operand_small(b).and_then(|n| i64::try_from(n).ok())
                    .and_then(|exp| bits.checked_mul(exp as u64))
                    .is_none_or(|bits| bits > MAX_BITS)
            {
                return Err(range_error(rt, "Maximum BigInt size exceeded"));
            }
            numeric::truncating_integer_op(rt, ty, op, a, b)
        }
        BinOp::LShift | BinOp::RShift => shift(rt, ty, a, b, (op == BinOp::LShift) != int::is_negative(b)),
        _ => numeric::truncating_integer_op(rt, ty, op, a, b),
    }
}

fn shift(rt: &mut Rt, ty: Gc<Type>, a: Value, b: Value, left: bool) -> PyResult<Value> {
    if is_zero(a) {
        return int::Output::Js(ty).convert(rt, a);
    }
    let amount = int::operand_small(b).and_then(|n| i64::try_from(n).ok()).map_or(u64::MAX, i64::unsigned_abs);
    if !left && amount >= int::magnitude_bits(a) {
        return int::Output::Js(ty).convert(rt, int_value(if int::is_negative(a) { -1 } else { 0 }));
    }
    if amount > MAX_BITS || (left && amount + int::magnitude_bits(a) > MAX_BITS) {
        return Err(range_error(rt, "Maximum BigInt size exceeded"));
    }
    numeric::truncating_integer_op(
        rt,
        ty,
        if left { BinOp::LShift } else { BinOp::RShift },
        a,
        int_value(amount as i64),
    )
}

pub(super) fn unary(rt: &mut Rt, op: UnaryOp, n: Value) -> PyResult<Value> {
    let out = output(rt)?;
    numeric::unary_as(rt, out, op, n)
}

fn wrap(rt: &mut Rt, args: &[Value], signed: bool) -> PyResult<Value> {
    let bits = js_to_number(rt, arg(args, 0))?;
    let bits = if bits.is_nan() { 0.0 } else { bits.trunc() };
    if !(0.0..=9_007_199_254_740_991.0).contains(&bits) {
        return Err(range_error(
            rt,
            "Invalid value: not (convertible to) a safe integer",
        ));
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
    MethodDef::method("__int__", NativeFn::NoArgs(python_integer)),
    MethodDef::method("__index__", NativeFn::NoArgs(python_integer)),
    MethodDef::method("__bool__", NativeFn::NoArgs(truth)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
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

/// A `BigInt.prototype` method taking `this` plus any arguments.
const fn proto_method(
    name: &'static str,
    f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> MethodDef {
    MethodDef::method(
        name,
        NativeFn::Positional {
            min: 1,
            max: NativeFn::VARARGS,
            f,
        },
    )
}

static PROTO_METHODS: &[MethodDef] = &js_receivers([
    // `thisBigIntValue` reads a BigInt or its wrapper's payload; a number radix converts
    // without guest code.
    proto_method("toString", to_string)
        .with_js_length(0)
        .as_leaf_when(SigEffects::ALLOCATES.union(SigEffects::THROWS), &[LeafArg::Any, LeafArg::Number]),
    proto_method("toLocaleString", to_locale_string).with_js_length(0),
    proto_method("valueOf", value_of).with_js_length(0),
]);
