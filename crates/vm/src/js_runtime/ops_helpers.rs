//! `ECMAScript` conversions, comparisons and the slow paths of the JS opcodes.

use abi::Value;
use compiler::opflags::{
    JS_OP_ADD, JS_OP_AEQ, JS_OP_ANE, JS_OP_BITAND, JS_OP_BITOR, JS_OP_BITXOR, JS_OP_DIV,
    JS_OP_GE, JS_OP_GT, JS_OP_IN, JS_OP_INSTANCEOF, JS_OP_LE, JS_OP_LT, JS_OP_MOD, JS_OP_MUL,
    JS_OP_POW, JS_OP_PREPARE_KEY, JS_OP_SEQ, JS_OP_SHL, JS_OP_SHR, JS_OP_SNE, JS_OP_SUB, JS_OP_USHR,
    JS_UNARY_BITNOT, JS_UNARY_BOOL, JS_UNARY_DEC, JS_UNARY_INC, JS_UNARY_NEG, JS_UNARY_NOT,
    JS_UNARY_POS, JS_UNARY_TONUMERIC, JS_UNARY_TOSTRING, JS_UNARY_TYPEOF,
};
use objects::compare::RichOp;
use objects::number::{self, BinOp, UnaryOp};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{
    BuiltinType, Exc, Gc, Name, PyResult, Rt, Slot, attribute, attrs, call, container, float, instance, int,
    mro, repr,
};

use super::{
    JS_ARRAY_PROTO_KEY, JS_ERROR_TYPE, JS_FUNCTION_PROTO_KEY,
    JS_NUMBER_PROTO_KEY, JS_OBJECT_PROTO_KEY, JS_RANGE_ERROR_TYPE, JS_REFERENCE_ERROR_TYPE,
    JS_STRING_PROTO_KEY, JS_SYNTAX_ERROR_TYPE, JS_TYPE_ERROR_TYPE, arguments, bigint, binds_receiver,
    call_this, globals, int_value, is_callable, name, new_str, number_value, promise, properties,
    rust_text, state_rt, str_is, symbols, type_error, type_rt,
};
use crate::state::{NameSlot, VmThread};

/// The longest prototype chain walked before giving up (guards against cycles).
pub(super) const MAX_CHAIN: usize = 10_000;

// ---------------------------------------------------------------------------------------
// Conversions.
// ---------------------------------------------------------------------------------------

/// `ToInt32` of a double.
#[inline]
pub const fn js_to_int32_f64(f: f64) -> i32 {
    // Below 2^63 in magnitude the truncation is an exact `i64` whose low 32 bits are the
    // result: one conversion, and no `trunc`/`fmod` call to give the operator handlers
    // that inline this a stack frame. NaN fails the test.
    if f.abs() < 9_223_372_036_854_775_808.0 {
        return f as i64 as i32;
    }
    // Otherwise the value is `mantissa * 2^shift` with `shift >= 11`: its low 32 bits are
    // zero from `shift >= 32` on (infinities and NaN included), else the shifted mantissa's.
    let bits = f.to_bits();
    let shift = ((bits >> 52) & 0x7ff) as i64 - 1075;
    if shift >= 32 {
        return 0;
    }
    let low = (((bits & ((1 << 52) - 1)) | (1 << 52)) << shift) as u32;
    (if f < 0.0 { low.wrapping_neg() } else { low }) as i32
}

/// The double of an int or float value, without conversion.
pub fn number_of(value: Value) -> Option<f64> {
    if value.is_int() {
        let f = value.as_int() as f64;
        return Some(f);
    }
    value.is_float().then(|| value.as_f64())
}

/// Whether `value` is a JS primitive (not an object).
pub fn is_primitive(value: Value) -> bool {
    !value.is_heap() || value.is_str() || value.is_bigint() || bigint::integer(value).is_some()
}

/// `StringToNumber`.
pub fn string_to_number(text: &str) -> f64 {
    let trimmed = text.trim_matches(is_js_space);
    if trimmed.is_empty() {
        return 0.0;
    }
    let (radix, digits) = match trimmed.get(..2) {
        Some("0x" | "0X") => (16, &trimmed[2..]),
        Some("0o" | "0O") => (8, &trimmed[2..]),
        Some("0b" | "0B") => (2, &trimmed[2..]),
        _ => (10, trimmed),
    };
    if radix != 10 {
        if digits.is_empty() {
            return f64::NAN;
        }
        let mut value = 0.0_f64;
        for c in digits.chars() {
            let Some(d) = c.to_digit(radix) else { return f64::NAN };
            value = value.mul_add(f64::from(radix), f64::from(d));
        }
        return value;
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let valid = trimmed
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
        && trimmed.bytes().any(|b| b.is_ascii_digit());
    if !valid {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// `WhiteSpace` or `LineTerminator`.
pub const fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}' | '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// `ToNumber`.
///
/// # Errors
/// Propagates errors of user `valueOf`/`toString` methods.
pub fn js_to_number(rt: &mut Rt, val: Value) -> PyResult<f64> {
    if let Some(f) = number_of(val) {
        return Ok(f);
    }
    if bigint::integer(val).is_some() {
        return Err(type_error(rt, bigint::TO_NUMBER));
    }
    if symbols::is_symbol(rt, val) {
        return Err(type_error(rt, "Cannot convert a symbol to a number"));
    }
    if val.is_bool() {
        return Ok(if val.as_bool() { 1.0 } else { 0.0 });
    }
    if val.is_none() {
        return Ok(0.0);
    }
    if val.is_undefined() || !val.is_heap() {
        return Ok(f64::NAN);
    }
    if let Some(text) = Gc::<Str>::exact(val) {
        return Ok(string_to_number(&rust_text(text)));
    }
    if val.is_bigint() {
        return int::to_f64(rt, val);
    }
    if let Some(f) = float::value(rt, val) {
        return Ok(f);
    }
    let primitive = to_primitive(rt, val, PrimitiveHint::Number)?;
    js_to_number(rt, primitive)
}

/// Whether `value` is already the result of `ToNumeric`: a number or a JS BigInt.
fn is_numeric(value: Value) -> bool {
    value.is_int() || value.is_float() || value.is_bigint() || bigint::integer(value).is_some()
}

/// `ToNumeric`. Unlike `ToNumber`, a BigInt primitive stays an integer.
fn to_numeric(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if is_numeric(value) {
        return Ok(value);
    }
    if let Some(number) = float::value(rt, value) {
        return Ok(Value::from_f64(number));
    }
    let primitive = to_primitive(rt, value, PrimitiveHint::Number)?;
    if is_numeric(primitive) {
        return Ok(primitive);
    }
    Ok(number_value(js_to_number(rt, primitive)?))
}

/// `ToInt32`.
///
/// # Errors
/// Propagates [`js_to_number`]'s errors.
pub fn js_to_int32(rt: &mut Rt, val: Value) -> PyResult<i32> {
    if val.is_int() {
        let i = val.as_int() as i32;
        return Ok(i);
    }
    Ok(js_to_int32_f64(js_to_number(rt, val)?))
}

/// `ToUint32`.
///
/// # Errors
/// Propagates [`js_to_number`]'s errors.
pub fn js_to_uint32(rt: &mut Rt, val: Value) -> PyResult<u32> {
    let u = js_to_int32(rt, val)? as u32;
    Ok(u)
}

/// The spellings that need no formatting, including both signs of zero.
fn special_number_text(f: f64) -> Option<&'static str> {
    if f == 0.0 {
        Some("0")
    } else if f.is_nan() {
        Some("NaN")
    } else if f == f64::INFINITY {
        Some("Infinity")
    } else if f == f64::NEG_INFINITY {
        Some("-Infinity")
    } else {
        None
    }
}

/// Formats a finite, nonzero double into stack storage. The shortest mantissa plus
/// exponent, or fixed notation in [1e-6, 1e21), easily fits in 64 bytes.
fn finite_number_text(f: f64, bytes: &mut [u8; 64]) -> &str {
    objects::json::js_decimal(f, bytes)
}

/// `Number::toString(10)` for primitive conversion and compiled joins, using caller scratch.
pub fn number_text(f: f64, bytes: &mut [u8; 64]) -> &str {
    special_number_text(f).unwrap_or_else(|| finite_number_text(f, bytes))
}

/// `Number::toString(10)`, for callers that need owned Rust text.
pub fn number_to_text(f: f64) -> String {
    number_text(f, &mut [0; 64]).to_owned()
}

/// `Number::toString(10)`, without allocating a temporary Rust string. An integral value
/// below [`string::SMALL_INT_STRS`] gets the shared string an int immediate gets.
pub(super) fn number_to_string(rt: &mut Rt, f: f64) -> PyResult<Value> {
    if f >= 0.0 && f < string::SMALL_INT_STRS as f64 && f.fract() == 0.0 {
        return string::from_i64(rt, f as i64);
    }
    if let Some(text) = special_number_text(f) {
        return name(rt, text);
    }
    new_str(rt, finite_number_text(f, &mut [0; 64]))
}

/// Name of an integer property index; intern the common index `"0"`.
pub(super) fn integer_to_string(rt: &mut Rt, n: i64) -> PyResult<Value> {
    if n == 0 {
        return name(rt, "0");
    }
    string::from_i64(rt, n)
}

/// `ToString`, as a string value.
///
/// # Errors
/// Propagates errors of user `toString`/`valueOf` methods.
pub fn js_to_string(rt: &mut Rt, val: Value) -> PyResult<Value> {
    to_string_with::<false>(rt, val)
}

/// `ToString` with Bun's error messages for failed coercion.
pub(super) fn bun_to_string(rt: &mut Rt, val: Value) -> PyResult<Value> {
    to_string_with::<true>(rt, val)
}

fn to_string_with<const BUN: bool>(rt: &mut Rt, val: Value) -> PyResult<Value> {
    match val {
        v if v.is_str() => Ok(v),
        v if v.is_int() => string::from_i64(rt, v.as_int()),
        v if v.is_float() => number_to_string(rt, v.as_f64()),
        v if v.is_undefined() => name(rt, "undefined"),
        v if v.is_none() => name(rt, "null"),
        v if v.is_bool() => name(rt, if v.as_bool() { "true" } else { "false" }),
        v if v.is_bigint() => new_str(rt, &int::decimal_text(v)),
        v if !v.is_heap() => repr::to_str(rt, v),
        v if let Some(n) = bigint::integer(v) => new_str(rt, &int::decimal_text(n)),
        v if symbols::is_symbol(rt, v) => Err(type_error(rt, "Cannot convert a symbol to a string")),
        v => {
            let primitive = to_primitive_with::<BUN>(rt, v, PrimitiveHint::String)?;
            to_string_with::<BUN>(rt, primitive)
        }
    }
}

/// `ToString` as Rust text.
pub fn to_text(rt: &mut Rt, val: Value) -> PyResult<String> {
    let text = js_to_string(rt, val)?;
    Ok(Gc::<Str>::exact(text).map_or_else(String::new, rust_text))
}

/// The preferred result type for a JavaScript object conversion.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PrimitiveHint {
    Default,
    Number,
    String,
}

impl PrimitiveHint {
    const fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Number => "number",
            Self::String => "string",
        }
    }
}

/// The JS prototype a wrapper or function subclass inherits after its class members.
fn inherited_proto(rt: &Rt, obj: Value) -> Option<Value> {
    globals::wrapper_proto(rt, obj).or_else(|| super::function_base::instance_proto(rt, obj))
}

/// `ToPrimitive`, including an object's well-known `Symbol.toPrimitive` hook.
pub(super) fn to_primitive(rt: &mut Rt, val: Value, hint: PrimitiveHint) -> PyResult<Value> {
    to_primitive_with::<false>(rt, val, hint)
}

fn to_primitive_with<const BUN: bool>(rt: &mut Rt, val: Value, hint: PrimitiveHint) -> PyResult<Value> {
    if is_primitive(val) || symbols::is_symbol(rt, val) {
        return Ok(val);
    }
    let key = symbols::to_primitive(rt);
    if !key.is_unbound() {
        let method = get_prop(rt, val, key)?;
        if !method.is_undefined() && !method.is_none() {
            if !is_callable(rt, method) {
                let message = if BUN {
                    "Symbol.toPrimitive is not a function, undefined, or null"
                } else {
                    "Symbol.toPrimitive is not callable"
                };
                return Err(type_error(rt, message));
            }
            // A getter may have produced the only reference to `method`.
            let result = abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, method);
                let hint = name(rt, hint.name())?;
                call_this(rt, method, val, &[hint])
            })?;
            if is_primitive(result) || symbols::is_symbol(rt, result) {
                return Ok(result);
            }
            let message = if BUN { "Symbol.toPrimitive returned an object" } else { "Cannot convert object to primitive value" };
            return Err(type_error(rt, message));
        }
    }
    let order = if hint == PrimitiveHint::String {
        ["toString", "valueOf"]
    } else {
        ["valueOf", "toString"]
    };
    let base_exception = rt.ty(BuiltinType::BaseException);
    let is_python_object = lacks_js_object_model(rt, val);
    for method in order {
        let key = name(rt, method)?;
        let found = if is_python_object {
            let found = attribute::getattr_opt(rt, val, key)?;
            match found {
                Some(f) if is_callable(rt, f) => {
                    let result = call::call(rt, f, &[], Value::NONE)?;
                    if is_primitive(result) || symbols::is_symbol(rt, result) {
                        return Ok(result);
                    }
                }
                _ => {}
            }
            continue;
        } else {
            get_prop(rt, val, key)?
        };
        if is_callable(rt, found) {
            let result = call_this(rt, found, val, &[])?;
            if is_primitive(result) || symbols::is_symbol(rt, result) {
                return Ok(result);
            }
        }
    }
    if is_python_object {
        if mro::is_subtype(rt.type_of(val), base_exception) {
            return globals::error_text(rt, val);
        }
        if is_callable(rt, val) {
            return function_text(rt, val);
        }
        if super::collections::is_iterator(rt, val) {
            return super::protos::object_to_string(rt, Value::NONE, &[val]);
        }
        // A JS builtin's instance (`Map`, `WeakRef`, …) has no `toString` of its own but a
        // `Symbol.toStringTag`: `Object.prototype.toString` answers `[object Tag]`.
        let tag = symbols::to_string_tag(rt);
        if !tag.is_unbound() && symbols::get(rt, val, tag)?.is_some_and(|tag| tag.is_str()) {
            return super::protos::object_to_string(rt, Value::NONE, &[val]);
        }
        return repr::to_str(rt, val);
    }
    let message = if BUN { "No default value" } else { "Cannot convert object to primitive value" };
    Err(type_error(rt, message))
}

/// Whether the object `val` has no JS object model: no dict (a JS object), list (an array),
/// proxy, iterator or generator with a JS prototype, JS class or builtin with a JS view, or
/// builtin a class wraps or extends. `ToPrimitive` reads such an object's Python attributes.
fn lacks_js_object_model(rt: &Rt, val: Value) -> bool {
    !val.is_dict()
        && !val.is_list()
        && Gc::<Dict>::downcast(val).is_none()
        && arguments::items(rt, val).is_none()
        && !super::proxy::is_proxy(rt, val)
        && super::iterators::instance_proto(rt, val).is_none()
        && !super::class_prototype::has_view(rt.type_of(val))
        && !super::class_prototype::uses_class_prototype_protocol(rt, val)
        && inherited_proto(rt, val).is_none()
}

/// Whether JS arithmetic applies Python's operators to `value` (x2's interop: `ndarray + 1`,
/// `date - date`): an object with no JS object model ([`lacks_js_object_model`]) that is no
/// primitive, symbol, callable, exception (a JS error) or instance of one of the runtime's
/// JS types (module `js`: `WeakRef`, `Promise`, …).
///
/// # Errors
/// Propagates a failed lookup of the type's `__module__`.
fn is_python_operand(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if is_primitive(value) || symbols::is_symbol(rt, value) || is_callable(rt, value) || !lacks_js_object_model(rt, value) {
        return Ok(false);
    }
    let ty = rt.type_of(value);
    if mro::is_subtype(ty, rt.ty(BuiltinType::BaseException)) {
        return Ok(false);
    }
    let module_key = rt.name(Name::Module);
    let module = dict::lookup(rt, super::type_namespace(ty), module_key)?;
    Ok(!module.and_then(Gc::<Str>::exact).is_some_and(|module| str_is(module, "js")))
}

/// The Python operator of the JS binary operator `op` for [`is_python_operand`] values:
/// `+ - * / % **` and the bitwise operators but `>>>`, which Python lacks.
const fn python_binop(op: u32) -> Option<BinOp> {
    Some(match op {
        JS_OP_ADD => BinOp::Add,
        JS_OP_SUB => BinOp::Sub,
        JS_OP_MUL => BinOp::Mul,
        JS_OP_DIV => BinOp::TrueDiv,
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

/// `Function.prototype.toString`: a JS function's original source text, else a placeholder
/// body (classes, natives, Python callables and functions compiled without source).
pub fn function_text(rt: &mut Rt, func: Value) -> PyResult<Value> {
    if let Some(function) = Gc::<crate::function::Function>::exact(func)
        && let Some(source) = crate::code::js_function_source(super::vm_of(rt), function.code())?
        && source.is_str()
    {
        return Ok(source);
    }
    let key = name(rt, "__name__")?;
    let shown = match attribute::getattr_opt(rt, func, key)? {
        Some(n) if n.is_str() => Gc::<Str>::exact(n).map_or_else(String::new, rust_text),
        _ => String::new(),
    };
    if Gc::<Type>::downcast(func).is_some() {
        return new_str(rt, &format!("class {shown} {{ }}"));
    }
    new_str(rt, &format!("function {shown}() {{ [native code] }}"))
}

/// `typeof val`.
///
/// # Errors
/// Only allocation failures.
pub fn js_typeof(rt: &mut Rt, val: Value) -> PyResult<Value> {
    name(rt, typeof_spelling(rt, val))
}

/// The nonallocating portion of `typeof`; also used by the baseline tier.
pub fn typeof_spelling(rt: &Rt, val: Value) -> &'static str {
    if val.is_undefined() {
        "undefined"
    } else if val.is_none() {
        "object"
    } else if val.is_bool() {
        "boolean"
    } else if val.is_int() || val.is_float() || val.is_bigint() {
        "number"
    } else if val.is_str() {
        "string"
    } else if bigint::integer(val).is_some() {
        "bigint"
    } else if symbols::is_symbol(rt, val) {
        "symbol"
    } else if !val.is_heap() {
        "undefined"
    } else if is_callable(rt, val) {
        "function"
    } else {
        "object"
    }
}

/// `ToBoolean`. Always inlined: the interpreter's call-free handler variants test truth
/// with it (`ops::js`), and a call would give each of them a frame.
#[inline(always)]
pub fn js_truthy(val: Value) -> bool {
    if val.is_bool() {
        return val.as_bool();
    }
    if val.is_int() {
        return val.as_int() != 0;
    }
    if val.is_float() {
        let f = val.as_f64();
        return !(f == 0.0 || f.is_nan());
    }
    if val.is_none() || val.is_undefined() {
        return false;
    }
    if let Some(text) = Gc::<Str>::exact(val) {
        return string::len(text) != 0;
    }
    bigint::integer(val).is_none_or(|n| !bigint::is_zero(n))
}

/// `===`.
pub fn js_strict_eq(a: Value, b: Value) -> bool {
    if a == b {
        return !a.is_float() || !a.as_f64().is_nan();
    }
    if let Some(x) = Gc::<Str>::exact(a) {
        return Gc::<Str>::exact(b).is_some_and(|y| string::eq(x, y));
    }
    if let (Some(x), Some(y)) = (number_of(a), number_of(b)) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (bigint::integer(a), bigint::integer(b)) {
        return objects::numeric::compare(x, y, RichOp::Eq);
    }
    if a.is_bigint() && b.is_bigint() {
        return int::exact_order(a, b) == Some(core::cmp::Ordering::Equal);
    }
    false
}

/// `SameValueZero` (`includes`, `Map`/`Set` keys): `===` except `NaN` equals itself.
pub fn same_value_zero(a: Value, b: Value) -> bool {
    if let (Some(x), Some(y)) = (number_of(a), number_of(b))
        && x.is_nan()
        && y.is_nan()
    {
        return true;
    }
    js_strict_eq(a, b)
}

/// Whether `value` is a JS number (int, float or big int).
const fn is_number(value: Value) -> bool {
    value.is_int() || value.is_float() || value.is_bigint()
}

/// `==`.
///
/// # Errors
/// Propagates errors of user `valueOf`/`toString` methods.
pub fn js_abstract_eq(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    let nullish = |v: Value| v.is_none() || v.is_undefined();
    if nullish(a) || nullish(b) {
        return Ok(nullish(a) && nullish(b));
    }
    if symbols::is_symbol(rt, a) || symbols::is_symbol(rt, b) {
        if symbols::is_symbol(rt, a) && !is_primitive(b) && !symbols::is_symbol(rt, b) {
            return Ok(a == to_primitive(rt, b, PrimitiveHint::Default)?);
        }
        if symbols::is_symbol(rt, b) && !is_primitive(a) && !symbols::is_symbol(rt, a) {
            return Ok(to_primitive(rt, a, PrimitiveHint::Default)? == b);
        }
        return Ok(a == b);
    }
    if bigint::integer(a).is_some() || bigint::integer(b).is_some() {
        return with_primitives(rt, PrimitiveHint::Default, a, b, |rt, a, b| {
            if symbols::is_symbol(rt, a) || symbols::is_symbol(rt, b) {
                return Ok(false);
            }
            Ok(bigint::compare(rt, a, b, RichOp::Eq)?.unwrap_or(false))
        });
    }
    if (is_number(a) && is_number(b)) || (a.is_str() && b.is_str()) || (a.is_bool() && b.is_bool()) {
        return Ok(js_strict_eq(a, b));
    }
    if is_primitive(a) && is_primitive(b) {
        let x = js_to_number(rt, a)?;
        let y = js_to_number(rt, b)?;
        return Ok(x == y);
    }
    if !is_primitive(a) && !is_primitive(b) {
        return Ok(a == b);
    }
    let (object, primitive) = if is_primitive(a) { (b, a) } else { (a, b) };
    if primitive.is_bool() {
        // Abstract equality converts the boolean, not the object, to a number first.
        return js_abstract_eq(rt, object, int_value(i64::from(primitive.as_bool())));
    }
    let converted = to_primitive(rt, object, PrimitiveHint::Default)?;
    js_abstract_eq(rt, converted, primitive)
}

/// `a < b`: `None` when either side is `NaN` after conversion.
///
/// # Errors
/// Propagates errors of user `valueOf`/`toString` methods.
pub fn js_compare_lt(rt: &mut Rt, a: Value, b: Value) -> PyResult<Option<bool>> {
    compare_lt(rt, a, b, false)
}

/// `>` and `<=` reverse the comparison, but still coerce the source operands left to right.
fn compare_lt(rt: &mut Rt, a: Value, b: Value, reverse: bool) -> PyResult<Option<bool>> {
    if let (Some(x), Some(y)) = (number_of(a), number_of(b)) {
        return Ok((!x.is_nan() && !y.is_nan()).then_some(if reverse { y < x } else { x < y }));
    }
    with_primitives(rt, PrimitiveHint::Number, a, b, |rt, first, second| {
        let (pa, pb) = if reverse { (second, first) } else { (first, second) };
        compare_primitives_lt(rt, pa, pb)
    })
}

/// `ToPrimitive` (`hint`) of `a` then `b`, then `op` on the results. A primitive
/// produced by user `valueOf`/`toString` stays rooted until `op` returns, since the other
/// conversion and BigInt or string work can collect.
fn with_primitives<R>(
    rt: &mut Rt,
    hint: PrimitiveHint,
    a: Value,
    b: Value,
    op: impl FnOnce(&mut Rt, Value, Value) -> PyResult<R>,
) -> PyResult<R> {
    let first = to_primitive(rt, a, hint)?;
    if !(first.is_heap() && first != a) && is_primitive(b) {
        return op(rt, first, b);
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, first);
        let second = to_primitive(rt, b, hint)?;
        roots.set(1, second);
        op(rt, first, second)
    })
}

/// `IsLessThan` once both operands are primitives.
fn compare_primitives_lt(rt: &mut Rt, pa: Value, pb: Value) -> PyResult<Option<bool>> {
    if let (Some(x), Some(y)) = (Gc::<Str>::exact(pa), Gc::<Str>::exact(pb)) {
        return Ok(Some(string::compare_utf16(x, y).is_lt()));
    }
    if bigint::integer(pa).is_some() || bigint::integer(pb).is_some() {
        return bigint::compare(rt, pa, pb, RichOp::Lt);
    }
    if (pa.is_bigint() || pb.is_bigint())
        && let Some(order) = int::exact_order(pa, pb)
    {
        return Ok(Some(order.is_lt()));
    }
    let x = js_to_number(rt, pa)?;
    let y = js_to_number(rt, pb)?;
    Ok(if x.is_nan() || y.is_nan() { None } else { Some(x < y) })
}

// ---------------------------------------------------------------------------------------
// Operators.
// ---------------------------------------------------------------------------------------

/// The JS binary operator `op` (`compiler::opflags::JS_OP_*`). An arithmetic or bitwise
/// operator ([`python_binop`]) with a Python operand ([`is_python_operand`]) is Python's
/// (`a.__add__(b)`, then `b.__radd__(a)`), except `+` with a string, which concatenates.
///
/// # Errors
/// Propagates conversion errors and those of the Python operator; `TypeError` for
/// `in`/`instanceof` on non-objects.
pub fn js_binop_slow(vm: &mut VmThread, op: u32, a: Value, b: Value) -> PyResult<Value> {
    let rt = &mut vm.rt;
    if let Some(python) = python_binop(op)
        && !(op == JS_OP_ADD && (a.is_str() || b.is_str()))
        && (is_python_operand(rt, a)? || is_python_operand(rt, b)?)
    {
        return number::binary_op(rt, python, a, b);
    }
    binop(rt, op, a, b)
}

/// [`js_binop_slow`] on a runtime.
pub fn binop(rt: &mut Rt, op: u32, a: Value, b: Value) -> PyResult<Value> {
    if op == JS_OP_ADD
        && let Some(joined) = js_concat_primitive(rt, a, b)
    {
        return joined;
    }
    // BigInt operands are primitives: they go straight to the integer kernels, without the
    // `ToPrimitive` and coercion layers below (what the traces' `js_bigint_*` helpers call).
    if op <= JS_OP_USHR {
        if let Some(result) = bigint::try_binary(rt, op, a, b) {
            return result;
        }
    } else if op <= JS_OP_GE
        && let Some(holds) = bigint::js_bigint_compare(op, a, b)
    {
        return Ok(Value::from_bool(holds));
    }
    match op {
        JS_OP_ADD => add(rt, a, b),
        JS_OP_SUB | JS_OP_MUL | JS_OP_DIV | JS_OP_MOD | JS_OP_POW => arithmetic(rt, op, a, b),
        JS_OP_BITAND | JS_OP_BITOR | JS_OP_BITXOR | JS_OP_SHL | JS_OP_SHR | JS_OP_USHR => {
            with_primitives(rt, PrimitiveHint::Number, a, b, |rt, a, b| {
                let (x, y) = (bigint::integer(a), bigint::integer(b));
                if x.is_some() || y.is_some() {
                    return bigint::arithmetic(rt, op, x, y);
                }
                if op == JS_OP_USHR {
                    let x = js_to_uint32(rt, a)?;
                    let y = js_to_uint32(rt, b)?;
                    return Ok(int_value(i64::from(x >> (y & 31))));
                }
                let x = js_to_int32(rt, a)?;
                let y = js_to_int32(rt, b)?;
                let shift = (y as u32) & 31;
                let result = match op {
                    JS_OP_BITAND => x & y,
                    JS_OP_BITOR => x | y,
                    JS_OP_BITXOR => x ^ y,
                    JS_OP_SHL => x.wrapping_shl(shift),
                    _ => x >> shift,
                };
                Ok(int_value(i64::from(result)))
            })
        }
        JS_OP_SEQ => Ok(Value::from_bool(js_strict_eq(a, b))),
        JS_OP_SNE => Ok(Value::from_bool(!js_strict_eq(a, b))),
        JS_OP_AEQ => Ok(Value::from_bool(js_abstract_eq(rt, a, b)?)),
        JS_OP_ANE => Ok(Value::from_bool(!js_abstract_eq(rt, a, b)?)),
        JS_OP_LT => Ok(Value::from_bool(js_compare_lt(rt, a, b)? == Some(true))),
        JS_OP_GT => Ok(Value::from_bool(compare_lt(rt, a, b, true)? == Some(true))),
        JS_OP_LE => Ok(Value::from_bool(compare_lt(rt, a, b, true)? == Some(false))),
        JS_OP_GE => Ok(Value::from_bool(js_compare_lt(rt, a, b)? == Some(false))),
        JS_OP_IN => Ok(Value::from_bool(has_property(rt, b, a)?)),
        JS_OP_INSTANCEOF => Ok(Value::from_bool(instance_of(rt, a, b)?)),
        JS_OP_PREPARE_KEY => prepare_property_key(rt, a, b),
        _ => Err(rt.raise(Exc::SystemError, format_args!("bad JS_BINOP operator {op}"))),
    }
}

/// `a + b` of an exact string and a string, number, boolean, `null` or `undefined`.
///
/// Those are their own `ToPrimitive`, and their `ToString` runs no code, so the join is one
/// allocation ([`string::concat_ascii`]: a number's digits never become a string of their
/// own). `None` for any other pair (objects, symbols, `BigInt`s), which [`add`] converts.
/// The `+` slow paths of every tier try it first.
#[inline]
pub fn js_concat_primitive(rt: &mut Rt, a: Value, b: Value) -> Option<PyResult<Value>> {
    let (text, other, text_first) = match Gc::<Str>::exact(a) {
        Some(text) => (text, b, true),
        None => (Gc::<Str>::exact(b)?, a, false),
    };
    if let Some(other_text) = Gc::<Str>::exact(other) {
        let (left, right) = if text_first { (text, other_text) } else { (other_text, text) };
        return Some(string::concat_utf16(rt, left, right));
    }
    if other.is_int() {
        return Some(string::concat_i64(rt, text, other.as_int(), !text_first));
    }
    if other.is_float() {
        return Some(js_concat_number(rt, text, other.as_f64(), !text_first));
    }
    let spelling = if other.is_undefined() {
        "undefined"
    } else if other.is_none() {
        "null"
    } else if other.is_bool() {
        if other.as_bool() { "true" } else { "false" }
    } else {
        return None;
    };
    Some(string::concat_ascii(rt, text, spelling.as_bytes(), !text_first))
}

/// JavaScript's `text + f` (`f + text` when `number_first`): `Number::toString(10)` of `f`
/// formatted on the stack and joined to `text` in one allocation. [`js_concat_primitive`]
/// and the JIT's `str + float` helper call it.
///
/// # Errors
/// Only allocation failures.
pub fn js_concat_number(rt: &mut Rt, text: Gc<Str>, f: f64, number_first: bool) -> PyResult<Value> {
    if string::len(text) == 0 {
        return number_to_string(rt, f);
    }
    let mut digits = [0; 64];
    string::concat_ascii(rt, text, number_text(f, &mut digits).as_bytes(), number_first)
}

/// `a + b`.
fn add(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    if a.is_int() && b.is_int() {
        return Ok(a.int_add(b).unwrap_or_else(|| number_value(number_of(a).unwrap_or(0.0) + number_of(b).unwrap_or(0.0))));
    }
    if let (Some(x), Some(y)) = (number_of(a), number_of(b)) {
        return Ok(Value::from_f64(x + y));
    }
    with_primitives(rt, PrimitiveHint::Default, a, b, |rt, pa, pb| {
        if pa.is_str() || pb.is_str() {
            let left = js_to_string(rt, pa)?;
            let right = js_to_string(rt, pb)?;
            let (Some(left), Some(right)) = (Gc::<Str>::exact(left), Gc::<Str>::exact(right)) else {
                return Err(rt.raise(Exc::SystemError, "ToString returned a non-string"));
            };
            return string::concat_utf16(rt, left, right);
        }
        let (a, b) = (bigint::integer(pa), bigint::integer(pb));
        if a.is_some() || b.is_some() {
            return bigint::arithmetic(rt, JS_OP_ADD, a, b);
        }
        let x = js_to_number(rt, pa)?;
        let y = js_to_number(rt, pb)?;
        let both_int_like = !pa.is_float() && !pb.is_float();
        Ok(if both_int_like { number_value(x + y) } else { Value::from_f64(x + y) })
    })
}

/// JavaScriptCore's upper bound for repeated squaring instead of the platform power function.
pub const JS_POW_INTEGER_LIMIT: f64 = 1000.0;

// SAFETY: libm's scalar power takes no pointers and is total on binary64 inputs.
unsafe extern "C" {
    /// Platform power on two doubles, without JavaScript's exponentiation special cases.
    #[link_name = "pow"]
    pub safe fn js_pow_libm(x: f64, y: f64) -> f64;
}

/// JS `**` on doubles.
#[inline]
pub fn js_pow(x: f64, y: f64) -> f64 {
    if y.is_nan() || (x.abs() == 1.0 && y.is_infinite()) {
        return f64::NAN;
    }
    match y {
        0.0 => return 1.0,
        1.0 => return x,
        2.0 => return x * x,
        3.0 => return x * (x * x),
        _ => {}
    }
    // Rounded as JavaScriptCore's `operationMathPow` rounds (Bun's results): `±0.5` through
    // a square root, an integer exponent in `0..=1000` by repeated squaring, the rest by
    // `pow`. The square roots special-case the zeros and infinities `sqrt` gets wrong.
    if y == 0.5 {
        return if x == 0.0 {
            0.0
        } else if x.abs() == f64::INFINITY {
            f64::INFINITY
        } else {
            x.sqrt()
        };
    }
    if y == -0.5 {
        return if x == 0.0 {
            f64::INFINITY
        } else if x.abs() == f64::INFINITY {
            0.0
        } else {
            1.0 / x.sqrt()
        };
    }
    if (0.0..=JS_POW_INTEGER_LIMIT).contains(&y) && y.trunc() == y {
        let (mut exponent, mut base, mut power) = (y as u32, x, 1.0);
        while exponent != 0 {
            if exponent & 1 != 0 {
                power *= base;
            }
            base *= base;
            exponent >>= 1;
        }
        return power;
    }
    js_pow_libm(x, y)
}

/// `-`, `*`, `/`, `%`, `**`.
fn arithmetic(rt: &mut Rt, op: u32, a: Value, b: Value) -> PyResult<Value> {
    if a.is_int() && b.is_int() {
        let (x, y) = (a.as_int(), b.as_int());
        let exact = match op {
            JS_OP_SUB => a.int_sub(b),
            JS_OP_MUL => a.int_mul(b).filter(|v| !(v.as_int() == 0 && (x < 0 || y < 0))),
            JS_OP_DIV if y != 0 && x % y == 0 && !(x == 0 && y < 0) => Value::int(x / y),
            JS_OP_MOD if y != 0 && !(x < 0 && x % y == 0) => Value::int(x % y),
            JS_OP_POW if (0..=64).contains(&y) => u32::try_from(y)
                .ok()
                .and_then(|e| x.checked_pow(e))
                .and_then(Value::int),
            _ => None,
        };
        if let Some(value) = exact {
            return Ok(value);
        }
    }
    with_primitives(rt, PrimitiveHint::Number, a, b, |rt, a, b| {
        let (x, y) = (bigint::integer(a), bigint::integer(b));
        if x.is_some() || y.is_some() {
            return bigint::arithmetic(rt, op, x, y);
        }
        let ints = !a.is_float() && !b.is_float();
        let x = js_to_number(rt, a)?;
        let y = js_to_number(rt, b)?;
        let result = match op {
            JS_OP_SUB => x - y,
            JS_OP_MUL => x * y,
            JS_OP_DIV => x / y,
            JS_OP_MOD => x % y,
            _ => js_pow(x, y),
        };
        Ok(if ints && op != JS_OP_DIV { number_value(result) } else { Value::from_f64(result) })
    })
}

/// The JS unary operator `op` (`compiler::opflags::JS_UNARY_*`); `-` and `~` of a Python
/// operand ([`is_python_operand`]) are Python's (`+x` stays `ToNumber`).
///
/// # Errors
/// Propagates conversion errors and those of the Python operator.
pub fn js_unary_slow(vm: &mut VmThread, op: u32, val: Value) -> PyResult<Value> {
    let rt = &mut vm.rt;
    match op {
        JS_UNARY_POS => {
            if val.is_int() || val.is_float() {
                return Ok(val);
            }
            Ok(number_value(js_to_number(rt, val)?))
        }
        JS_UNARY_NEG => {
            if val.is_int() && val.as_int() != 0 {
                return Ok(val.int_neg().unwrap_or_else(|| Value::from_f64(-number_of(val).unwrap_or(0.0))));
            }
            if val.is_int() {
                return Ok(Value::from_f64(-0.0));
            }
            if val.is_float() {
                return Ok(Value::from_f64(-val.as_f64()));
            }
            if is_python_operand(rt, val)? {
                return number::unary_op(rt, UnaryOp::Neg, val);
            }
            let primitive = to_primitive(rt, val, PrimitiveHint::Number)?;
            with_converted(rt, val, primitive, |rt, primitive| {
                if let Some(n) = bigint::integer(primitive) {
                    return bigint::unary(rt, UnaryOp::Neg, n);
                }
                Ok(number_value(-js_to_number(rt, primitive)?))
            })
        }
        JS_UNARY_BITNOT => {
            if is_python_operand(rt, val)? {
                return number::unary_op(rt, UnaryOp::Invert, val);
            }
            let primitive = to_primitive(rt, val, PrimitiveHint::Number)?;
            with_converted(rt, val, primitive, |rt, primitive| {
                if let Some(n) = bigint::integer(primitive) {
                    return bigint::unary(rt, UnaryOp::Invert, n);
                }
                Ok(int_value(i64::from(!js_to_int32(rt, primitive)?)))
            })
        }
        JS_UNARY_NOT => Ok(Value::from_bool(!js_truthy(val))),
        JS_UNARY_BOOL => Ok(Value::from_bool(js_truthy(val))),
        JS_UNARY_TONUMERIC => to_numeric(rt, val),
        compiler::opflags::JS_UNARY_SLOPPY_THIS => {
            if val.is_none() || val.is_undefined() {
                // SAFETY: the slow unary handler publishes its active function's frame.
                let function = unsafe {
                    let word = crate::frame::header(rt.thread().base, abi::FUNC_SLOT);
                    crate::function::frame_function(word)
                };
                Ok(function.builtins())
            } else {
                globals::to_object(rt, val)
            }
        }
        JS_UNARY_INC | JS_UNARY_DEC => {
            let value = to_numeric(rt, val)?;
            let increment = op == JS_UNARY_INC;
            if value.is_int() {
                Ok(int_value(value.as_int() + if increment { 1 } else { -1 }))
            } else if value.is_float() {
                Ok(Value::from_f64(
                    value.as_f64() + if increment { 1.0 } else { -1.0 },
                ))
            } else {
                with_converted(rt, val, value, |rt, value| {
                    if let Some(n) = bigint::integer(value) {
                        let step = if increment { JS_OP_ADD } else { JS_OP_SUB };
                        return bigint::arithmetic(rt, step, Some(n), Some(int_value(1)));
                    }
                    int::step_heap_int(rt, value, increment)
                })
            }
        }
        JS_UNARY_TYPEOF => js_typeof(rt, val),
        JS_UNARY_TOSTRING => js_to_string(rt, val),
        _ => Err(rt.raise(Exc::SystemError, format_args!("bad JS_UNARY operator {op}"))),
    }
}

/// Runs `op` on `value`, keeping it rooted when user conversion of `source` produced it.
pub(super) fn with_converted<R>(
    rt: &mut Rt,
    source: Value,
    value: Value,
    op: impl FnOnce(&mut Rt, Value) -> PyResult<R>,
) -> PyResult<R> {
    if value.is_heap() && value != source {
        return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, value);
            op(rt, value)
        });
    }
    op(rt, value)
}

/// Whether a lookup on `obj` starts at the receiver itself (`lookup_chain(obj, obj, …)`):
/// a native iterator, whose prototype is a mutable intrinsic, a native wrapper, or a
/// receiver whose `[[Prototype]]` `Object.setPrototypeOf` replaced ([`replaced_prototype`]).
#[inline]
fn walks_from_receiver(rt: &Rt, obj: Value) -> bool {
    super::iterators::native_kind(rt, obj).is_some()
        || globals::is_native_wrapper(rt, obj)
        || replaced_prototype(rt, obj)
}

/// Whether `Object.setPrototypeOf` replaced the `[[Prototype]]` of `obj`, a native receiver
/// ([`super::native_expando::prototype_override`]) or an instance of a JS class
/// ([`super::class_prototype::has_instance_proto`]): its own properties, then the chain from
/// that prototype, answer every lookup, and caches decline it.
#[inline]
pub(super) fn replaced_prototype(rt: &Rt, obj: Value) -> bool {
    super::native_expando::prototype_override(rt, obj).is_some()
        || super::class_prototype::has_instance_proto(rt, obj)
}

/// `key in obj`.
pub fn has_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<bool> {
    if walks_from_receiver(rt, obj) {
        let key = properties::key(rt, key)?;
        return Ok(lookup_chain(rt, obj, obj, key, false)?.is_some());
    }
    // The RHS check precedes ToPropertyKey; even formatting the key in this
    // error can call a user-defined toString or valueOf.
    if is_primitive(obj) || symbols::is_symbol(rt, obj) {
        return Err(type_error(rt, "Right-hand side of 'in' is not an object"));
    }
    if Gc::<Dict>::downcast(obj).is_some() {
        let key = properties::key(rt, key)?;
        return Ok(lookup_chain(rt, obj, obj, key, false)?.is_some()
            || super::lazy_globals::pending(rt, obj, key));
    }
    if super::proxy::is_proxy(rt, obj) {
        let key = properties::key(rt, key)?;
        return super::proxy::has(rt, obj, key);
    }
    if let Some(items) = arguments::items(rt, obj) {
        return Ok(arguments::lookup(rt, items, key, false)?.is_some());
    }
    let array = super::js_array(rt, obj);
    if array.is_some() && super::control::is_iterator_key(rt, key) {
        return Ok(super::control::iterator_property(rt, obj)?.is_some());
    }
    if symbols::is_symbol(rt, key) {
        return Ok(symbol_property(rt, obj, key, false)?.is_some());
    }
    if let Some(has) = super::typed_array::has_property(rt, obj, key, false)? {
        return Ok(has);
    }
    if let Some(items) = array {
        let text = if let Some(index) = canonical_index(key) {
            if list::has_own_index(items, index) {
                return Ok(true);
            }
            if key.is_str() { key } else { integer_to_string(rt, index as i64)? }
        } else {
            let text = js_to_string(rt, key)?;
            if Gc::<Str>::exact(text).is_some_and(|k| str_is(k, "length"))
                || canonical_index(text).is_some_and(|i| list::has_own_index(items, i))
            {
                return Ok(true);
            }
            text
        };
        if super::array_props::has_own(rt, items, text)? {
            return Ok(true);
        }
        let proto = super::array_props::array_prototype(rt, items)?;
        return Ok(lookup_chain(rt, proto, obj, text, false)?.is_some());
    }
    let key = js_to_string(rt, key)?;
    if let Some(function) = super::function_props::js_function(obj)
        && let Some(found) = super::function_props::lookup(rt, function, obj, key, false)?
    {
        return Ok(found.is_some());
    }
    if let Some(proto) = super::iterators::generator_member_start(rt, obj) {
        if super::native_props::expando_own(rt, obj, key)?.is_some() || lookup_chain(rt, proto, obj, key, false)?.is_some() {
            return Ok(true);
        }
    }
    match super::native_props::own(rt, obj, key)? {
        super::native_props::Own::Present(_) => return Ok(true),
        super::native_props::Own::Absent => {
            let proto = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
            if lookup_chain(rt, proto, obj, key, false)?.is_some() {
                return Ok(true);
            }
        }
        super::native_props::Own::NotNative => {}
    }
    if let Some(found) = super::class_prototype::reparented_instance_lookup(rt, obj, key, false)? {
        return Ok(found.is_some());
    }
    if let Some(found) = super::class_prototype::has_property(rt, obj, key)? {
        return Ok(found);
    }
    if attribute::getattr_opt(rt, obj, key)?.is_some() || globals::virtual_stack_property(rt, obj, key)?.is_some() {
        return Ok(true);
    }
    if super::class_prototype::instance_lookup(rt, obj, key, false)?.flatten().is_some() {
        return Ok(true);
    }
    match inherited_proto(rt, obj) {
        Some(proto) => Ok(lookup_chain(rt, proto, obj, key, false)?.is_some()),
        None => Ok(false),
    }
}

/// `value instanceof ctor` (`InstanceofOperator`).
pub(super) fn instance_of(rt: &mut Rt, value: Value, ctor: Value) -> PyResult<bool> {
    if is_primitive(ctor) || symbols::is_symbol(rt, ctor) {
        return Err(type_error(rt, "Right hand side of instanceof is not an object"));
    }
    let class = Gc::<Type>::downcast(ctor);
    let ordinary = class.and_then(|class| ordinary_instance_target(rt, ctor, class));
    // Without a `Symbol.hasInstance` method, the two types decide for an object that keeps
    // no prototype of its own ([`instance_of_type`]); their versions name them as they are.
    let decided = match (class, ordinary) {
        (Some(class), Some(_)) if value.is_obj() => {
            Some((class.version.get(), rt.type_of(value).version.get())).filter(|&(_, actual)| actual != 0)
        }
        _ => None,
    };
    if let Some((version, actual)) = decided {
        let answers = &super::vm_of(rt).interpreter().js_instance_answers;
        let (seen, seen_actual, answer) = answers[(version ^ actual) as usize % answers.len()].get();
        if (seen, seen_actual) == (version, actual) {
            return Ok(answer);
        }
    }
    if let Some(target) = ordinary && !target.is_unbound() {
        if let Some(map) = Gc::<Dict>::exact(value) && dict::metadata(map).is_none() {
            let proto = state_rt(rt, &JS_OBJECT_PROTO_KEY);
            return Ok(value != proto && target == proto);
        }
        if (value.is_list() || Gc::<Dict>::downcast(value).is_some())
            && let Some(answer) = has_instance_prototype(rt, value, target) { return Ok(answer); }
    }
    if ordinary.is_none() && let Some(result) = has_instance_hook(rt, value, ctor)? {
        return Ok(result);
    }
    if let Some(ty) = class {
        if let Some(answer) = instance_of_type(rt, value, ty) {
            if let Some((version, actual)) = decided {
                let answers = &super::vm_of(rt).interpreter().js_instance_answers;
                answers[(version ^ actual) as usize % answers.len()].set((version, actual, answer));
            }
            return Ok(answer);
        }
        // A value whose `[[Prototype]]` is its own state, or whose class's prototype chain
        // `Object.setPrototypeOf` changed, answers by its JS prototype chain.
        if !super::class_prototype::has_view(ty) {
            return Ok(mro::is_subtype(rt.type_of(value), ty));
        }
        let target = super::class_prototype::prototype_of_class(rt, ty)?;
        if let Some(found) = has_instance_prototype(rt, value, target) {
            return Ok(found);
        }
        return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, target);
            has_instance_prototype_slow(rt, value, target)
        });
    }
    if !is_callable(rt, ctor) {
        return Err(type_error(rt, "Right-hand side of 'instanceof' is not callable"));
    }
    if is_primitive(value) || symbols::is_symbol(rt, value) {
        return Ok(false);
    }
    let key = rt.name(Name::Prototype);
    if super::proxy::is_proxy(rt, ctor) {
        let target = super::proxy::get(rt, ctor, key, ctor)?;
        if is_primitive(target) {
            return Err(type_error(rt, "Function has non-object prototype in instanceof check"));
        }
        return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, target);
            has_instance_prototype_slow(rt, value, target)
        });
    }
    let flags = function_flags(ctor);
    let target = match attribute::getattr_opt(rt, ctor, key)? {
        Some(target) => target,
        None if flags.contains(compiler::CodeFlags::JS_CONSTRUCTABLE) => {
            super::materialize_function_prototype(rt, ctor)?
        }
        None if flags.contains(compiler::CodeFlags::JS) => Value::UNDEFINED,
        None => return Ok(false),
    };
    if flags.contains(compiler::CodeFlags::JS) && is_primitive(target) {
        return Err(type_error(rt, "Function has non-object prototype in instanceof check"));
    }
    match has_instance_prototype(rt, value, target) {
        Some(found) => Ok(found),
        None => abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, target);
            has_instance_prototype_slow(rt, value, target)
        }),
    }
}

/// A class's version guards its own and inherited statics; the versions of the two
/// builtin prototype dictionaries guard the ordinary tail of `@@hasInstance` lookup.
fn ordinary_instance_target(rt: &mut Rt, ctor: Value, class: Gc<Type>) -> Option<Value> {
    let version = class.version.get();
    if version == 0 { return None; }
    let function = Gc::<Dict>::exact(state_rt(rt, &JS_FUNCTION_PROTO_KEY))?;
    let object = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
    let slot = (version as usize) & 3;
    if let Some((guard, target)) = super::vm_of(rt).interpreter().js_instance_targets[slot].get()
        && guard == (version, function.keys_version.get(), object.keys_version.get())
    {
        return Some(target);
    }
    if has_instance_override(rt, ctor) { return None; }
    let target = super::cached_instance_target(rt, class).unwrap_or(Value::UNBOUND);
    let f = dict::keys_version(rt, function);
    let o = dict::keys_version(rt, object);
    if f != 0 && o != 0 {
        // Validating the unique live class version keeps its prototype reachable.
        super::vm_of(rt).interpreter().js_instance_targets[slot].set(Some(((version, f, o), target)));
    }
    Some(target)
}

/// `ctor[Symbol.hasInstance](value)` as a boolean when `ctor` has that method (none of the
/// builtin constructors does: their answer is `OrdinaryHasInstance`).
fn has_instance_hook(rt: &mut Rt, value: Value, ctor: Value) -> PyResult<Option<bool>> {
    let key = symbols::has_instance(rt);
    let handler = get_prop(rt, ctor, key)?;
    if handler.is_undefined() || handler.is_none() {
        return Ok(None);
    }
    if !is_callable(rt, handler) {
        return Err(type_error(rt, "Symbol.hasInstance is not a function, undefined, or null"));
    }
    let result = super::call_this(rt, handler, ctor, &[value])?;
    Ok(Some(js_truthy(result)))
}

/// Whether `ctor` has a `Symbol.hasInstance` method of its own or on `Function.prototype`
/// that `instanceof` must call, read without running code (an accessor counts as one). The
/// fast `instanceof` paths decline such constructors.
pub fn has_instance_override(rt: &Rt, ctor: Value) -> bool {
    let key = symbols::has_instance(rt);
    if key.is_unbound() {
        return false;
    }
    if let Some(ty) = Gc::<Type>::downcast(ctor) {
        return !super::class_prototype::class_symbol_misses(rt, ty, key)
            || !default_function_symbol_misses(rt, key);
    }
    let own = attrs::existing_dict(rt, ctor).is_some_and(|namespace| has_symbol_entry(rt, namespace, key));
    own || !default_function_symbol_misses(rt, key)
}

/// On the ordinary builtin tail, neither prototype has the symbol. A reparented
/// `Function.prototype` may lead to arbitrary objects (including a proxy), so decline.
fn default_function_symbol_misses(rt: &Rt, key: Value) -> bool {
    let function = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
    let object = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    let Some(function) = Gc::<Dict>::exact(function) else { return false };
    let Some(base) = Gc::<Dict>::exact(object) else { return false };
    properties::prototype_or_default(rt, function) == object
        && !has_symbol_entry(rt, function, key) && !has_symbol_entry(rt, base, key)
}

/// Whether `storage` has an entry for the symbol `key`, found by identity (symbols have no
/// equality of their own) without running Python.
pub(super) fn has_symbol_entry(rt: &Rt, storage: Gc<Dict>, key: Value) -> bool {
    if dict::has_only_exact_str_keys(&storage) { return false; }
    if let Some(found) = dict::lookup_fast(rt, storage, key) {
        return found.is_some();
    }
    let mut cursor = 0;
    while let Some((stored, _)) = dict::next_item(storage, &mut cursor) {
        if stored == key || (!stored.is_str() && !symbols::is_symbol_value(stored)) {
            return true;
        }
    }
    false
}

/// `OrdinaryHasInstance`'s prototype walk through `[[GetPrototypeOf]]`, for a chain that
/// reaches a proxy.
fn has_instance_prototype_slow(rt: &mut Rt, value: Value, target: Value) -> PyResult<bool> {
    let mut proto = super::proxy::get_prototype_of(rt, value)?;
    for _ in 0..MAX_CHAIN {
        if proto.is_none() || proto.is_undefined() || proto.is_unbound() {
            return Ok(false);
        }
        if proto == target {
            return Ok(true);
        }
        proto = super::proxy::get_prototype_of(rt, proto)?;
    }
    Ok(false)
}

/// `instanceof` on a Python-backed class when `value`'s type fixes the answer.
///
/// Returns `None` for objects with their own prototype state or a reparented class:
/// the caller walks the JS prototype chain. No user code runs here.
pub fn instance_of_type(rt: &Rt, value: Value, ty: Gc<Type>) -> Option<bool> {
    if is_primitive(value) || symbols::is_symbol(rt, value) {
        return Some(false);
    }
    if super::proxy::is_proxy(rt, value)
        || Gc::<Dict>::downcast(value).is_some()
        || super::js_array(rt, value).is_some()
        || super::function_props::js_function(value).is_some()
        || super::buffers::typed_array(&value).is_some()
        || globals::is_native_wrapper(rt, value)
        || super::buffers::array_buffer(&value).is_some()
        || super::class_prototype::reparented(rt, rt.type_of(value))
    {
        return None;
    }
    let ctor = ty.value(rt);
    if globals::is_array_ctor(rt, ctor) {
        return Some(arguments::is_array(rt, value));
    }
    if globals::is_object_ctor(rt, ctor) {
        return Some(true);
    }
    if super::dynamic_source::is_function_ctor(rt, ctor) {
        return Some(is_callable(rt, value));
    }
    let actual = rt.type_of(value);
    if mro::is_subtype(actual, ty) {
        return Some(true);
    }
    // Errors raised by the Python runtime answer to the matching JS error class.
    let python = [
        (&JS_ERROR_TYPE, BuiltinType::Exception),
        (&JS_TYPE_ERROR_TYPE, BuiltinType::TypeError),
        (&JS_RANGE_ERROR_TYPE, BuiltinType::ValueError),
        (&JS_RANGE_ERROR_TYPE, BuiltinType::IndexError),
        (&JS_REFERENCE_ERROR_TYPE, BuiltinType::NameError),
        (&JS_SYNTAX_ERROR_TYPE, BuiltinType::SyntaxError),
    ];
    Some(python.into_iter().any(|(key, builtin)| {
        type_rt(rt, key).is_some_and(|js| js.as_ptr() == ty.as_ptr())
            && mro::is_subtype(actual, rt.ty(builtin))
    }))
}

/// `value instanceof ctor` on an exact function, if reading `.prototype` cannot
/// invoke Python or another callback. `None` leaves the entire operation to the VM.
pub fn instance_of_function_fast(rt: &Rt, value: Value, ctor: Value) -> Option<bool> {
    Gc::<crate::function::Function>::exact(ctor)?;
    if has_instance_override(rt, ctor) {
        return None;
    }
    if is_primitive(value) {
        return Some(false);
    }
    let ty = rt.type_of(ctor);
    if ty.slot(Slot::GetAttribute) != rt.ty(BuiltinType::Object).slot(Slot::GetAttribute)
        || ty.slot(Slot::GetAttr).is_some()
        || mro::lookup_name(rt, ty, Name::Prototype).is_some()
    {
        return None;
    }
    let target = if let Some(namespace) = attrs::existing_dict(rt, ctor) {
        dict::lookup_fast(rt, namespace, rt.name(Name::Prototype))?
    } else {
        None
    };
    if function_flags(ctor).contains(compiler::CodeFlags::JS) && target.is_none_or(is_primitive) {
        // A missing prototype must be materialized by the VM; a primitive one throws.
        return None;
    }
    match target {
        Some(target) => has_instance_prototype(rt, value, target),
        None => Some(false),
    }
}

fn function_flags(ctor: Value) -> compiler::CodeFlags {
    Gc::<crate::function::Function>::exact(ctor)
        .map_or(compiler::CodeFlags::empty(), |func| compiler::CodeFlags::from_bits_retain(func.code().flags()))
}

/// The `[[Prototype]]` of a dict, an array or a function, read without allocating;
/// `undefined` for every other value.
fn instance_prototype(rt: &Rt, value: Value) -> Value {
    if let Some(storage) = Gc::<Dict>::downcast(value) {
        return properties::prototype_or_default(rt, storage);
    }
    if let Some(items) = Gc::<List>::exact(value) {
        return super::array_props::storage(items)
            .and_then(|storage| properties::prototype(rt, storage))
            .unwrap_or_else(|| state_rt(rt, &JS_ARRAY_PROTO_KEY));
    }
    if let Some(function) = super::function_props::js_function(value) {
        return super::function_props::prototype(rt, function);
    }
    if Gc::<crate::function::Function>::exact(value).is_some() {
        return state_rt(rt, &JS_FUNCTION_PROTO_KEY);
    }
    Value::UNDEFINED
}

/// The prototype walk of `instanceof` without user code; `None` when it reaches a proxy,
/// whose `getPrototypeOf` trap the caller must run.
fn has_instance_prototype(rt: &Rt, value: Value, target: Value) -> Option<bool> {
    let mut current = value;
    for _ in 0..MAX_CHAIN {
        if super::proxy::is_proxy(rt, current) {
            return None;
        }
        let proto = instance_prototype(rt, current);
        // A class instance's chain (class prototype views, an extended function's
        // prototype) is the caller's `[[GetPrototypeOf]]` walk.
        if proto.is_undefined() && current.is_obj() && !symbols::is_symbol_value(current) {
            return None;
        }
        if proto.is_none() || proto.is_undefined() || proto.is_unbound() {
            return Some(false);
        }
        if proto == target {
            return Some(true);
        }
        current = proto;
    }
    Some(false)
}

// ---------------------------------------------------------------------------------------
// Property access.
// ---------------------------------------------------------------------------------------

/// A canonical array index from an int, an integral non-negative float or a canonical
/// decimal string; `None` for anything else.
pub fn array_index(_rt: &mut Rt, key: Value) -> PyResult<Option<usize>> {
    Ok(canonical_index(key))
}

/// Canonical array index from a primitive number or a decimal string, with no coercion.
pub fn canonical_index(key: Value) -> Option<usize> {
    if key.is_int() {
        let index = key.as_int();
        return ((index as u64) < u64::from(u32::MAX)).then_some(index as usize);
    }
    if key.is_float() {
        let f = key.as_f64();
        let index = f as u32;
        return (index != u32::MAX && f64::from(index) == f).then_some(index as usize);
    }
    Gc::<Str>::exact(key).and_then(string::js_array_index)
}

/// Canonical array-index property names sort before other string keys.
pub(super) fn property_index(key: Gc<Str>) -> Option<u32> {
    string::js_array_index(key).map(|index| index as u32)
}

/// Looks `key` up in `start` and its prototype chain; accessor receivers remain `start`.
/// Non-dict prototypes (classes, instances) answer through Python attribute lookup.
pub fn chain_lookup(rt: &mut Rt, start: Value, key: Value) -> PyResult<Option<Value>> {
    lookup_chain(rt, start, start, key, true)
}

/// Indexed Get, including inherited data and accessors; `None` denotes true absence.
pub(crate) fn lookup_array_index(rt: &mut Rt, items: Gc<List>, index: usize) -> PyResult<Option<Value>> {
    if list::has_own_index(items, index) {
        return Ok(list::item_at(items, index));
    }
    let key = integer_to_string(rt, index as i64)?;
    let receiver = items.value(rt);
    if let Some(value) = super::array_props::get_own(rt, items, key, receiver)? {
        return Ok(Some(value));
    }
    let proto = super::array_props::array_prototype(rt, items)?;
    lookup_chain(rt, proto, receiver, key, true)
}

/// A plain object whose indexed `Get`s all find nothing: an exact dict without descriptor
/// metadata (so it inherits from `Object.prototype`), where neither its keys nor
/// `Object.prototype`'s include an array index or any other non-string, non-symbol key. Such
/// a read is `undefined` with no lookup, while [`Self::holds`] does: it checks in constant
/// time that neither dict's keys changed ([`dict::keys_epoch`]) and no prototype or
/// descriptor was set on the object since, so a callback run between reads
/// (`Array.from({ length: n }, fn)`) that adds an element anywhere on the chain sends the next
/// read through [`get_elem`] again.
#[derive(Clone, Copy)]
pub(super) struct IndexFree {
    object: Gc<Dict>,
    prototype: Gc<Dict>,
    own_keys: u64,
    inherited_keys: u64,
}

impl IndexFree {
    /// `value`'s proof, if it is such an object now. It scans both dicts' keys once.
    pub(super) fn of(rt: &Rt, value: Value) -> Option<Self> {
        let object = Gc::<Dict>::exact(value).filter(|&object| dict::metadata(object).is_none())?;
        let prototype = Gc::<Dict>::downcast(state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
        let no_index = |rt: &Rt, map: Gc<Dict>| {
            let mut cursor = 0;
            while let Some((key, _)) = dict::next_item(map, &mut cursor) {
                let named = match Gc::<Str>::exact(key) {
                    Some(text) => property_index(text).is_none(),
                    None => symbols::is_symbol(rt, key),
                };
                if !named {
                    return false;
                }
            }
            true
        };
        if !no_index(rt, object) || !no_index(rt, prototype) {
            return None;
        }
        Some(Self { object, prototype, own_keys: dict::keys_epoch(object), inherited_keys: dict::keys_epoch(prototype) })
    }

    /// Whether every indexed `Get` of the object still finds nothing.
    pub(super) fn holds(&self) -> bool {
        dict::metadata(self.object).is_none()
            && dict::keys_epoch(self.object) == self.own_keys
            && dict::keys_epoch(self.prototype) == self.inherited_keys
    }
}

/// Looks `key` up from `start` along the prototype chain; getters run against `receiver`.
/// `read` false reports presence only (`HasProperty`) and never calls a getter.
pub(super) fn lookup_chain(rt: &mut Rt, start: Value, receiver: Value, key: Value, read: bool) -> PyResult<Option<Value>> {
    let mut current = start;
    for _ in 0..MAX_CHAIN {
        if current.is_none() || current.is_undefined() || current.is_unbound() {
            return Ok(None);
        }
        let Some(storage) = Gc::<Dict>::downcast(current) else {
            if super::proxy::is_proxy(rt, current) {
                return if read {
                    super::proxy::get(rt, current, key, receiver).map(Some)
                } else {
                    Ok(super::proxy::has(rt, current, key)?.then_some(Value::TRUE))
                };
            }
            // A receiver keeping JS own properties beside its payload, a JS class instance
            // (on the chain of another object, or with a replaced prototype), or a native
            // function: its own properties, then its `[[Prototype]]`, accessors and methods
            // getting the original receiver rather than binding to this object.
            if super::native_expando::accepts(rt, current)
                || super::typed_array::is_buffer_family(current)
                || super::class_prototype::ordinary_instance(rt, current)
                || objects::descr::native_def(current).is_some()
            {
                if let Some(property) = properties::reflect_own(rt, current, key)? {
                    return if read { property.read(rt, receiver).map(Some) } else { Ok(Some(Value::TRUE)) };
                }
                if super::typed_array::element_key(current, key) { return Ok(None); }
                current = properties::object_prototype(rt, current)?;
                continue;
            }
            if let Some(found) = super::class_prototype::lookup_chain(rt, current, receiver, key, read)? {
                return Ok(found);
            }
            return if symbols::is_symbol(rt, key) {
                symbols::get(rt, current, key)
            } else {
                attribute::getattr_opt(rt, current, key)
            };
        };
        // `HasProperty` leaves a lazy data property pending.
        let found = if read { properties::own(rt, storage, key)? } else { properties::own_attributes(rt, storage, key)? };
        if let Some(property) = found {
            return if read { property.read(rt, receiver).map(Some) } else { Ok(Some(Value::TRUE)) };
        }
        current = properties::prototype_or_default(rt, storage);
    }
    Err(type_error(rt, "Cyclic __proto__ value"))
}

/// The prototype at which primitive property access starts, without allocating a wrapper.
#[inline]
fn primitive_prototype(rt: &Rt, obj: Value) -> Option<Value> {
    let key = if obj.is_str() {
        &JS_STRING_PROTO_KEY
    } else if obj.is_int() || obj.is_float() || obj.is_bigint() {
        &JS_NUMBER_PROTO_KEY
    } else if obj.is_bool() {
        &globals::JS_BOOLEAN_PROTO_KEY
    } else if bigint::integer(obj).is_some() {
        return Some(bigint::prototype(rt));
    } else {
        return None;
    };
    Some(state_rt(rt, key))
}

/// The symbol-keyed property `key` of `obj`; `read` runs accessors (`Get`), else it only
/// reports presence (`HasProperty`).
fn symbol_property(rt: &mut Rt, obj: Value, key: Value, read: bool) -> PyResult<Option<Value>> {
    if globals::is_native_wrapper(rt, obj) || replaced_prototype(rt, obj) {
        return lookup_chain(rt, obj, obj, key, read);
    }
    if let Some(property) = super::native_props::expando_own(rt, obj, key)? {
        return if read { property.read(rt, obj).map(Some) } else { Ok(Some(Value::TRUE)) };
    }
    if let Some(found) = super::class_prototype::property(rt, obj, key, read)? {
        return Ok(found);
    }
    if let Some(function) = super::function_props::js_function(obj)
        && let Some(found) = super::function_props::lookup(rt, function, obj, key, read)?
    {
        return Ok(found);
    }
    if let super::native_props::Own::Present(property) = super::native_props::intrinsic_own(rt, obj, key)? {
        return if read { property.read(rt, obj).map(Some) } else { Ok(Some(Value::TRUE)) };
    }
    if let Some(Some(property)) = super::typed_array::own_named(rt, obj, key)? {
        return if read { property.read(rt, obj).map(Some) } else { Ok(Some(Value::TRUE)) };
    }
    if super::typed_array::is_buffer_family(obj) {
        let proto = properties::object_prototype(rt, obj)?;
        return lookup_chain(rt, proto, obj, key, read);
    }
    if let Some(proto) = super::iterators::instance_proto(rt, obj) {
        return lookup_chain(rt, proto, obj, key, read);
    }
    if Gc::<Dict>::downcast(obj).is_some() {
        return lookup_chain(rt, obj, obj, key, read);
    }
    if promise::is_promise(rt, obj) {
        return promise::js_symbol_lookup(rt, obj, key, read);
    }
    if let Some(items) = super::js_array(rt, obj) {
        if let Some(storage) = super::array_props::storage(items)
            && let Some(property) = properties::own(rt, storage, key)?
        {
            return if read { property.read(rt, obj).map(Some) } else { Ok(Some(Value::UNDEFINED)) };
        }
        let proto = super::array_props::array_prototype(rt, items)?;
        return lookup_chain(rt, proto, obj, key, read);
    }
    if let Some(proto) = primitive_prototype(rt, obj) {
        return lookup_chain(rt, proto, obj, key, read);
    }
    if let Some(proto) = super::typed_array::prototype_override(rt, obj) {
        return lookup_chain(rt, proto, obj, key, read);
    }
    if let Some(value) = symbols::get(rt, obj, key)? {
        return Ok(Some(value));
    }
    if let Some(found) = super::class_prototype::instance_lookup(rt, obj, key, read)?.flatten() {
        return Ok(Some(found));
    }
    match inherited_proto(rt, obj) {
        Some(proto) => lookup_chain(rt, proto, obj, key, read),
        None => Ok(None),
    }
}

/// `obj.name` for the property name string `key`.
///
/// # Errors
/// `TypeError` on `undefined`/`null`; propagates lookup errors.
pub fn js_get_prop_slow(vm: &mut VmThread, obj: Value, name: Value) -> PyResult<Value> {
    if let Some(value) = super::named_property(&mut vm.rt, obj, name) { return Ok(value); }
    get_prop(&mut vm.rt, obj, name)
}

/// [`js_get_prop_slow`] on a runtime.
pub fn get_prop(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    if obj.is_dict() && let Some(value) = super::own_data(rt, obj, key) {
        return Ok(value);
    }
    if let Some(items) = arguments::items(rt, obj) {
        return Ok(arguments::lookup(rt, items, key, true)?.unwrap_or(Value::UNDEFINED));
    }
    if key == rt.name(Name::Prototype)
        && let Some(class) = Gc::<Type>::downcast(obj)
        && let Some(value) = super::data_prototype(rt, class)
    {
        return Ok(value);
    }
    if super::proxy::is_proxy(rt, obj) {
        let key = properties::key(rt, key)?;
        return super::proxy::get(rt, obj, key, obj);
    }
    if super::control::is_iterator_key(rt, key) || symbols::is_symbol(rt, key) {
        // `iterator_property` reports its own null/undefined error and the storage slots of
        // the built-in prototypes; other receivers keep their symbol keys as ordinary entries.
        if super::control::is_iterator_key(rt, key)
            && let Some(method) = super::control::iterator_property(rt, obj)?
        {
            return Ok(method);
        }
        if obj.is_none() || obj.is_undefined() {
            return Err(type_error(rt, "Cannot read properties of null or undefined"));
        }
        return Ok(symbol_property(rt, obj, key, true)?.unwrap_or(Value::UNDEFINED));
    }
    if let Some(value) = super::typed_array::get_property(rt, obj, key)? {
        return Ok(value);
    }
    get_ordinary_prop(rt, obj, key)
}

/// An inline field below the JS exotic-object hooks that no descriptor of the class
/// overrides; an inherited plain value (`EventEmitter.prototype._events = undefined`) is
/// shadowed by the own field, as in JS. Defining an own descriptor materializes the
/// instance dict and retires its inline values.
fn inline_class_field(rt: &mut Rt, obj: Value, name: Gc<Str>) -> Option<Value> {
    let (index, version) = inline_field_slot(rt, obj, name)?;
    let value = instance::inline_value(obj, index)?;
    if version != 0 {
        let slot = NameSlot { name: name.value(rt).to_bits(), epoch: rt.heap().collection_count(), version, index };
        super::vm_of(rt).interpreter().js_field.set(slot);
    }
    Some(value)
}

/// The inline slot that `obj[name]` reads, as [`inline_class_field`] finds it: its index,
/// and the class version under which the index stays valid while the slot holds a value
/// (0: not cacheable, a String wrapper's virtual indices depend on its contents).
fn inline_field_slot(rt: &mut Rt, obj: Value, name: Gc<Str>) -> Option<(u32, u32)> {
    let ty = Gc::<instance::Instance>::downcast(obj)?.ty();
    if !super::class_prototype::is_js_class(ty) {
        return None;
    }
    string::hash(rt, name);
    let index = attrs::key_index(ty, name)? as u32;
    instance::inline_value(obj, index)?;
    if !attribute::uses_generic_getattribute(rt, ty)
        || super::class_prototype::reparented(rt, ty)
        || mro::lookup_cached(rt, ty, name).is_some_and(|found| objects::slots::is_descriptor(rt, found))
    {
        return None;
    }
    let version = ty.version.get();
    let cacheable = version != 0 && !super::is_js_instance(rt, obj, &globals::JS_STRING_CTOR);
    Some((index, if cacheable { version } else { 0 }))
}

/// Ordinary `[[Get]]` of a non-symbol key, below the typed-array hook (which falls back
/// here, so this must never call back into it).
pub(super) fn get_ordinary_prop(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    if obj.is_obj() && key.is_str() {
        let slot = super::vm_of(rt).interpreter().js_field.get();
        if slot.name == key.to_bits()
            && slot.version == rt.type_of(obj).version.get()
            && slot.epoch == rt.heap().collection_count()
            && let Some(value) = instance::inline_value(obj, slot.index)
        {
            return Ok(unbind_js_method(rt, obj, value));
        }
    }
    get_ordinary_prop_uncached(rt, obj, key)
}

fn get_ordinary_prop_uncached(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    let key = if key.is_str() { key } else { js_to_string(rt, key)? };
    if walks_from_receiver(rt, obj) {
        return Ok(lookup_chain(rt, obj, obj, key, true)?.unwrap_or(Value::UNDEFINED));
    }
    let text = Gc::<Str>::exact(key);
    if Gc::<Dict>::downcast(obj).is_some() {
        if let Some(value) = chain_lookup(rt, obj, key)? {
            return Ok(value);
        }
        return Ok(super::lazy_globals::resolve(rt, obj, key)?.unwrap_or(Value::UNDEFINED));
    }
    if super::proxy::is_proxy(rt, obj) {
        return super::proxy::get(rt, obj, key, obj);
    }
    if let Some(property) = super::native_props::expando_own(rt, obj, key)? {
        return property.read(rt, obj);
    }
    if promise::is_promise(rt, obj) {
        return Ok(promise::js_lookup(rt, obj, key)?.unwrap_or(Value::UNDEFINED));
    }
    if let Some(items) = super::js_array(rt, obj) {
        if text.is_some_and(|t| str_is(t, "length")) {
            return Ok(int_value(i64::try_from(list::len(items)).unwrap_or(i64::MAX)));
        }
        if let Some(index) = text.and_then(string::js_array_index)
            && list::has_own_index(items, index)
        {
            return Ok(list::item_at(items, index).expect("own array index"));
        }
        if let Some(value) = super::array_props::get_own(rt, items, key, obj)? {
            return Ok(value);
        }
        let proto = super::array_props::array_prototype(rt, items)?;
        return Ok(lookup_chain(rt, proto, obj, key, true)?.unwrap_or(Value::UNDEFINED));
    }
    if let Some(string_value) = Gc::<Str>::exact(obj) {
        if text.is_some_and(|t| str_is(t, "length")) {
            return Ok(int_value(i64::try_from(string::utf16_len(string_value)).unwrap_or(i64::MAX)));
        }
        if let Some(index) = text.and_then(string::js_array_index)
            && let Some(unit) = string::utf16_char_at(rt, string_value, index)?
        {
            return Ok(unit);
        }
    }
    if let Some(proto) = primitive_prototype(rt, obj) {
        return Ok(lookup_chain(rt, proto, obj, key, true)?.unwrap_or(Value::UNDEFINED));
    }
    // A `String` object's own `length` and indices (String exotic objects, §10.4.3).
    if let Some(data) = globals::string_object_data(rt, obj)
        && let Some(t) = text
    {
        if str_is(t, "length") {
            return Ok(int_value(i64::try_from(string::utf16_len(data)).unwrap_or(i64::MAX)));
        }
        if let Some(index) = string::js_array_index(t)
            && let Some(unit) = string::utf16_char_at(rt, data, index)?
        {
            return Ok(unit);
        }
    }
    if let Some(name) = text
        && let Some(value) = inline_class_field(rt, obj, name)
    {
        return Ok(unbind_js_method(rt, obj, value));
    }
    if obj.is_none() || obj.is_undefined() {
        let shown = text.map_or_else(String::new, rust_text);
        let what = if obj.is_none() { "null" } else { "undefined" };
        return Err(type_error(rt, format_args!("Cannot read properties of {what} (reading '{shown}')")));
    }
    if !obj.is_heap() {
        let proto = state_rt(rt, &JS_OBJECT_PROTO_KEY);
        return Ok(chain_lookup(rt, proto, key)?.unwrap_or(Value::UNDEFINED));
    }
    // A JS generator object inherits from its function's `prototype`.
    if let Some(proto) = super::iterators::generator_member_start(rt, obj)
        && let Some(value) = lookup_chain(rt, proto, obj, key, true)?
    {
        return Ok(value);
    }
    if let Some(function) = super::function_props::js_function(obj)
        && let Some(found) = super::function_props::lookup(rt, function, obj, key, true)?
    {
        return Ok(found.unwrap_or(Value::UNDEFINED));
    }
    if let super::native_props::Own::Present(property) = super::native_props::intrinsic_own(rt, obj, key)? {
        return property.read(rt, obj);
    }
    if let Some(found) = super::class_prototype::reparented_instance_lookup(rt, obj, key, true)? {
        return Ok(found.unwrap_or(Value::UNDEFINED));
    }
    let found = match super::class_prototype::get_property(rt, obj, key)? {
        // A class's whole static chain missed (it ends at `Function.prototype`, or at
        // `null` once `Object.setPrototypeOf` cut it).
        Some(None) => return Ok(Value::UNDEFINED),
        Some(found) => found,
        None if let Some((_, getter)) = text.and_then(|name| super::ordinary_getter(rt, obj, name)) => {
            return call_this(rt, getter.value(rt), obj, &[]);
        }
        None => attribute::getattr_opt(rt, obj, key)?.map(|value| unbind_js_method(rt, obj, value)),
    };
    if let Some(value) = found {
        return Ok(value);
    }
    if let Some(value) = globals::virtual_stack_property(rt, obj, key)? {
        return Ok(value);
    }
    if let Some(found) = super::class_prototype::instance_lookup(rt, obj, key, true)? {
        return Ok(found.unwrap_or(Value::UNDEFINED));
    }
    if let Some(proto) = super::iterators::instance_proto(rt, obj)
        && let Some(value) = lookup_chain(rt, proto, obj, key, true)?
    {
        return Ok(value);
    }
    // Wrapper and function subclasses inherit the builtin prototype after class members.
    if let Some(proto) = inherited_proto(rt, obj) {
        return Ok(lookup_chain(rt, proto, obj, key, true)?.unwrap_or(Value::UNDEFINED));
    }
    if let Some(method) = promise::awaitable_lookup(rt, obj, key)? {
        return Ok(method);
    }
    if let Some(func) = Gc::<crate::function::Function>::exact(obj)
        && let Some(t) = text
    {
        if str_is(t, "prototype") && func.code().has_flags(compiler::CodeFlags::JS_CONSTRUCTABLE) {
            return super::materialize_function_prototype(rt, obj);
        }
        // A compiled JS function's `length` and `name` are its own properties
        // (`function_props`), absent once deleted; these are a Python function's.
        let python = !func.code().has_flags(compiler::CodeFlags::JS);
        if python && str_is(t, "length") {
            let code = func.code();
            if let Some(length) = crate::code::js_function_length(super::vm_of(rt), code)? {
                return Ok(int_value(i64::from(length)));
            }
            let hidden_this = usize::from(
                code.has_flags(compiler::CodeFlags::JS_THIS)
                    || code.has_flags(compiler::CodeFlags::METHOD),
            );
            let arity = code.argcount().saturating_sub(hidden_this);
            return Ok(int_value(i64::try_from(arity).unwrap_or(i64::MAX)));
        }
        if python && str_is(t, "name") {
            return Ok(func.field(crate::function::FunctionField::Name));
        }
        if str_is(t, "prototype") {
            let code = func.code();
            let async_gen = code.has_flags(compiler::CodeFlags::ASYNC_GENERATOR);
            if async_gen || code.has_flags(compiler::CodeFlags::GENERATOR) {
                let proto = super::iterators::generator_proto(rt, async_gen);
                let object = properties::create(rt, proto)?;
                attribute::setattr(rt, obj, key, object)?;
                return Ok(object);
            }
        }
    }
    if is_callable(rt, obj) {
        let proto = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
        if let Some(value) = chain_lookup(rt, proto, key)? {
            return Ok(value);
        }
    }
    let base_exception = rt.ty(BuiltinType::BaseException);
    if let Some(t) = text
        && mro::is_subtype(rt.type_of(obj), base_exception)
    {
        if str_is(t, "message") {
            return repr::to_str(rt, obj);
        }
        if str_is(t, "name") {
            let shown = rt.type_of(obj).display_name().to_string();
            return new_str(rt, &shown);
        }
    }
    Ok(chain_lookup(rt, state_rt(rt, &JS_OBJECT_PROTO_KEY), key)?.unwrap_or(Value::UNDEFINED))
}

/// `obj.name = val`.
///
/// # Errors
/// `TypeError` on `undefined`/`null`; propagates store errors.
pub fn js_set_prop_slow(vm: &mut VmThread, obj: Value, name: Value, val: Value) -> PyResult<()> {
    set_prop(&mut vm.rt, obj, name, val)
}

/// [`js_set_prop_slow`] on a runtime.
pub fn set_prop(rt: &mut Rt, obj: Value, key: Value, val: Value) -> PyResult<()> {
    if super::proxy::is_proxy(rt, obj) {
        return set_proxy_prop(rt, obj, key, val);
    }
    if super::control::is_iterator_key(rt, key) || symbols::is_symbol(rt, key) {
        return set_symbol_prop(rt, obj, key, val);
    }
    if super::typed_array::set_property(rt, obj, key, val)? {
        return Ok(());
    }
    set_ordinary_prop(rt, obj, key, val)
}

/// A strict assignment to a proxy: the `set` trap's `false` throws.
fn set_proxy_prop(rt: &mut Rt, obj: Value, key: Value, val: Value) -> PyResult<()> {
    let key = properties::key(rt, key)?;
    let done = abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        super::proxy::set(rt, obj, key, val, obj)
    })?;
    if done {
        return Ok(());
    }
    let shown = Gc::<Str>::exact(key).map_or_else(|| "Symbol()".to_owned(), rust_text);
    Err(type_error(rt, format_args!("'set' on proxy: trap returned falsish for property '{shown}'")))
}

/// `obj[key] = val` for a symbol `key`, which never coerces to a string name.
fn set_symbol_prop(rt: &mut Rt, obj: Value, key: Value, val: Value) -> PyResult<()> {
    if obj.is_none() || obj.is_undefined() {
        return Err(type_error(rt, "Cannot set properties of null or undefined"));
    }
    if super::control::is_iterator_key(rt, key)
        && super::control::set_iterator_property(rt, obj, Some(val))?
    {
        return Ok(());
    }
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        return properties::set(rt, storage, key, val);
    }
    if let Some(items) = super::js_array(rt, obj) {
        return super::array_props::set(rt, items, key, val);
    }
    if !super::is_js_object(obj) {
        return set_primitive_prop(rt, obj, key, val);
    }
    if super::native_props::set(rt, obj, key, val)?
        || super::typed_array::set_symbol_property(rt, obj, key, val)?
    {
        return Ok(());
    }
    if super::class_prototype::descriptor_storage(rt, obj).is_some() || super::class_prototype::follows_js_chain(rt, obj) {
        return store_instance_property(rt, obj, key, val);
    }
    if super::class_prototype::set_property(rt, obj, key, val)? {
        return Ok(());
    }
    if let Some(function) = super::function_props::js_function(obj)
        && super::function_props::set(rt, function, key, val)?
    {
        return Ok(());
    }
    symbols::set(rt, obj, key, val)
}

/// A primitive cannot acquire an own property, but an inherited setter takes the original
/// receiver. A String's virtual own indices and `length` still shadow its prototype.
fn set_primitive_prop(rt: &mut Rt, obj: Value, key: Value, val: Value) -> PyResult<()> {
    if let Some(text) = Gc::<Str>::exact(obj)
        && let Some(name) = Gc::<Str>::exact(key)
        && (str_is(name, "length")
            || string::js_array_index(name).is_some_and(|index| index < string::utf16_len(text)))
    {
        return Ok(());
    }
    let proto = if let Some(proto) = primitive_prototype(rt, obj) {
        proto
    } else if symbols::is_symbol_value(obj) {
        properties::object_prototype(rt, obj)?
    } else {
        return Ok(());
    };
    super::proxy::set(rt, proto, key, val, obj)?;
    Ok(())
}

fn store_instance_property(rt: &mut Rt, obj: Value, key: Value, val: Value) -> PyResult<()> {
    if super::proxy::set(rt, obj, key, val, obj)? { Ok(()) } else { Err(type_error(rt, "Attempted to assign to readonly property.")) }
}

/// Ordinary `[[Set]]` of a non-symbol key, below the typed-array hook (which falls back
/// here, so this must never call back into it).
pub(super) fn set_ordinary_prop(rt: &mut Rt, obj: Value, key: Value, val: Value) -> PyResult<()> {
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        let key = properties::key(rt, key)?;
        return properties::set(rt, storage, key, val);
    }
    let key = if key.is_str() { key } else { js_to_string(rt, key)? };
    if super::class_prototype::descriptor_storage(rt, obj).is_some() || super::class_prototype::follows_js_chain(rt, obj) {
        return store_instance_property(rt, obj, key, val);
    }
    let text = Gc::<Str>::exact(key);
    if let Some(items) = super::js_array(rt, obj) {
        if let Some(index) = text.and_then(string::js_array_index)
            && !list::is_js_locked(items)
        {
            return set_index(rt, items, index, val);
        }
        // Ordinary `[[Set]]`: an accessor a class extending `Array` declares runs its setter,
        // a method it declares is shadowed by an own property.
        return super::array_props::set(rt, items, key, val);
    }
    if obj.is_none() || obj.is_undefined() {
        let shown = text.map_or_else(String::new, rust_text);
        let what = if obj.is_none() { "null" } else { "undefined" };
        return Err(type_error(rt, format_args!("Cannot set properties of {what} (setting '{shown}')")));
    }
    match globals::store_key(key) {
        // An error's stack properties become ordinary own properties before a store.
        Some(globals::StoreKey::Stack) => globals::materialize_stack(rt, obj)?,
        Some(globals::StoreKey::Proto)
            if super::class_prototype::set_instance_property(rt, obj, key, val)?
                || inherited_accessor_store(rt, obj, key, val)? =>
        {
            return Ok(());
        }
        _ => {}
    }
    if let Some(function) = super::function_props::js_function(obj)
        && super::function_props::set(rt, function, key, val)?
    {
        return Ok(());
    }
    if !super::is_js_object(obj) {
        return set_primitive_prop(rt, obj, key, val);
    }
    if super::native_props::set(rt, obj, key, val)?
        || super::class_prototype::set_property(rt, obj, key, val)?
    {
        return Ok(());
    }
    match attribute::setattr(rt, obj, key, val) {
        Err(_) if getter_only(rt, obj, key) && rt.catch(objects::Exc::AttributeError) => {
            Err(type_error(rt, "Attempted to assign to readonly property."))
        }
        result => result,
    }
}

/// Ordinary `[[Set]]` of `key` on `obj` when `obj` lacks it and its prototype chain first meets
/// it as an accessor with a setter, which runs with `obj` as `this` (`obj.__proto__ = p` meets
/// `Object.prototype`'s). `false` for anything else: an own property, data on the chain, no
/// property, or a proxy, which the receiver's own store protocol handles.
fn inherited_accessor_store(rt: &mut Rt, obj: Value, key: Value, val: Value) -> PyResult<bool> {
    if properties::reflect_own(rt, obj, key)?.is_some() {
        return Ok(false);
    }
    let mut current = properties::object_prototype(rt, obj)?;
    for _ in 0..MAX_CHAIN {
        if current.is_none() || current.is_undefined() || super::proxy::is_proxy(rt, current) {
            return Ok(false);
        }
        if let Some(property) = properties::reflect_own(rt, current, key)? {
            if !property.accessor() || property.setter().is_undefined() {
                return Ok(false);
            }
            call_this(rt, property.setter(), obj, &[val])?;
            return Ok(true);
        }
        current = properties::object_prototype(rt, current)?;
    }
    Ok(false)
}

/// A JS method read as a property (`const f = obj.method`) is the function itself: Python's
/// attribute protocol binds a class's functions to the instance, which JS does at the call.
fn unbind_js_method(rt: &Rt, obj: Value, value: Value) -> Value {
    if let Some(method) = Gc::<objects::descr::BoundMethod>::downcast(value)
        && method.receiver() == obj
        && super::function_props::js_function(method.function()).is_some()
        && super::class_prototype::has_view(rt.type_of(obj))
    {
        return method.function();
    }
    value
}

/// Whether `obj`'s class resolves `key` to an accessor without a setter, whose refused
/// store is a JS `TypeError`.
fn getter_only(rt: &Rt, obj: Value, key: Value) -> bool {
    let Some(text) = Gc::<Str>::exact(key) else { return false };
    mro::lookup_cached(rt, rt.type_of(obj), text).is_some_and(|found| {
        rt.is_exact(found, BuiltinType::Property)
            && objects::descr::cached_setter(found).is_none_or(|setter| setter.is_none())
    })
}

/// Changes the JS array length, leaving any newly exposed indices absent.
pub fn resize_list(rt: &mut Rt, items: Gc<List>, length: usize) -> PyResult<()> {
    list::resize_js(rt, items, length)
}

/// The largest array length, 2^32 − 1; array indices are below it.
pub(crate) const MAX_ARRAY_LENGTH: usize = 4_294_967_295;

/// `items[index] = val`, leaving any skipped indices absent. An `index` of 2^32 − 1 or more
/// is no array index and stores an ordinary property.
pub fn set_index(rt: &mut Rt, items: Gc<List>, index: usize, val: Value) -> PyResult<()> {
    let length = list::len(items);
    if index < length {
        // SAFETY: the slot is within the current backing store.
        unsafe { list::set_item_unchecked(rt, items, index, val) };
        return Ok(());
    }
    if index >= MAX_ARRAY_LENGTH {
        // Not an array index (ECMA-262 §6.1.7): an ordinary property, length unchanged.
        let key = integer_to_string(rt, i64::try_from(index).unwrap_or(i64::MAX))?;
        return super::array_props::set(rt, items, key, val);
    }
    if index == length {
        return list::append(rt, items, val);
    }
    list::resize_js(rt, items, index + 1)?;
    // SAFETY: resize_js published this slot and nothing intervened.
    unsafe { list::set_item_unchecked(rt, items, index, val) };
    Ok(())
}

/// `obj.name` as a method: `(callable, receiver)`, `receiver` being `NO_SELF` when the
/// callee does not take `this`.
///
/// # Errors
/// `TypeError` on `undefined`/`null`; propagates lookup errors.
pub fn js_load_method_slow(vm: &mut VmThread, obj: Value, name: Value) -> PyResult<(Value, Value)> {
    let rt = &mut vm.rt;
    if let Some(value) = super::named_property(rt, obj, name) {
        return method_with_receiver(rt, Some(value), obj);
    }
    let with_receiver = |found: Option<Value>| match found {
        // A native type's method descriptor (`Map.prototype.get` reached through a replaced
        // prototype) takes the receiver too, as `call_this` passes it.
        Some(method) if binds_receiver(method)
            || matches!(objects::descr::native_entry(method), Some(objects::descr::NativeEntry::Unbound { .. })) => (method, obj),
        Some(method) => (method, Value::NO_SELF),
        None => (Value::UNDEFINED, Value::NO_SELF),
    };
    if walks_from_receiver(rt, obj) {
        let key = properties::key(rt, name)?;
        let found = lookup_chain(rt, obj, obj, key, true)?;
        return method_with_receiver(rt, found, obj);
    }
    if !name.is_str() && (super::control::is_iterator_key(rt, name) || symbols::is_symbol(rt, name)) {
        let value = get_prop(rt, obj, name)?;
        return Ok(if value.is_undefined() { (value, Value::NO_SELF) } else { with_receiver(Some(value)) });
    }
    if let Some(items) = arguments::items(rt, obj) {
        let found = arguments::lookup(rt, items, name, true)?;
        return method_with_receiver(rt, found, obj);
    }
    let key = if name.is_str() { name } else { js_to_string(rt, name)? };
    if let Some(property) = super::native_props::expando_own(rt, obj, key)? {
        let value = property.read(rt, obj)?;
        return method_with_receiver(rt, Some(value), obj);
    }
    if plain_native_function_key(rt, obj, key) {
        let proto = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
        return Ok(with_receiver(chain_lookup(rt, proto, key)?));
    }
    if let Some(found) = super::class_prototype::reparented_instance_lookup(rt, obj, key, true)? {
        if let Some(method) = found && super::buffers::typed_array(&obj).is_some() {
            return Ok(super::typed_array::method_window(obj, method));
        }
        return Ok(with_receiver(found));
    }
    // A JS async generator's type methods are its prototype's while its lookup starts at
    // an untouched default (`iterators::async_generator_customized`).
    if uses_python_methods(rt, obj) && !super::iterators::async_generator_customized(rt, obj) {
        return python_method(rt, obj, key);
    }
    if let Some(window) = super::typed_array::get_method(rt, obj, key)? {
        return Ok(window);
    }
    if Gc::<Dict>::downcast(obj).is_some() {
        let found = match chain_lookup(rt, obj, key)? {
            Some(value) => Some(value),
            None => super::lazy_globals::resolve(rt, obj, key)?,
        };
        return method_with_receiver(rt, found, obj);
    }
    if super::proxy::is_proxy(rt, obj) {
        let value = super::proxy::get(rt, obj, key, obj)?;
        return method_with_receiver(rt, Some(value), obj);
    }
    if promise::is_promise(rt, obj) {
        return Ok(with_receiver(promise::js_lookup(rt, obj, key)?));
    }
    if super::js_array(rt, obj).is_some() || Gc::<Str>::exact(obj).is_some() {
        return Ok(with_receiver(Some(get_ordinary_prop(rt, obj, key)?)));
    }
    if let Some(proto) = primitive_prototype(rt, obj) {
        return Ok(with_receiver(lookup_chain(rt, proto, obj, key, true)?));
    }
    if obj.is_none() || obj.is_undefined() || !obj.is_heap() {
        let value = get_prop(rt, obj, key)?;
        return Ok(with_receiver(Some(value)));
    }
    if let Some(proto) = super::iterators::generator_member_start(rt, obj)
        && let Some(method) = lookup_chain(rt, proto, obj, key, true)?
    {
        return Ok(with_receiver(Some(method)));
    }
    if let Some(function) = super::function_props::js_function(obj)
        && let Some(found) = super::function_props::lookup(rt, function, obj, key, true)?
    {
        return Ok(with_receiver(Some(found.unwrap_or(Value::UNDEFINED))));
    }
    if let super::native_props::Own::Present(property) = super::native_props::intrinsic_own(rt, obj, key)? {
        let value = property.read(rt, obj)?;
        return Ok(with_receiver(Some(value)));
    }
    if is_callable(rt, obj) && Gc::<Type>::downcast(obj).is_none() {
        let proto = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
        if let Some(method) = chain_lookup(rt, proto, key)? {
            return Ok(with_receiver(Some(method)));
        }
    }
    if super::uses_class_prototype_protocol(rt, obj) {
        match super::class_prototype::get_property(rt, obj, key)? {
            Some(Some(value)) => return Ok(with_receiver(Some(value))),
            None => {
                if let Some(value) = attribute::getattr_opt(rt, obj, key)? {
                    return Ok((value, Value::NO_SELF));
                }
            }
            Some(None) => return Ok((Value::UNDEFINED, Value::NO_SELF)),
        }
        let proto = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
        return Ok(with_receiver(chain_lookup(rt, proto, key)?));
    }
    python_method(rt, obj, key)
}

/// Whether a method load of the string `key` on `object` reads `Function.prototype`'s chain
/// alone: a native function without JS own properties (nor `[[Prototype]]` override), for a
/// key other than its virtual `length` and `name` (`nativeFn.call`, `.apply`, `.bind`).
/// What the method caches' `NativeFunction` receivers prove per hit.
fn plain_native_function_key(rt: &Rt, object: Value, key: Value) -> bool {
    objects::descr::native_def(object).is_some()
        && objects::descr::native_js_properties(object).is_none()
        && Gc::<Str>::exact(key).is_some_and(|s| !str_is(s, "length") && !str_is(s, "name"))
        && !replaced_prototype(rt, object)
}

/// Whether `JS_LOAD_METHOD` can use Python's `LOAD_METHOD` ([`python_method`]).
///
/// This excludes `[[Get]]` through JS storage families, exotics and prototype protocols
/// handled earlier by [`js_load_method_slow`].
///
/// Fixed by `type(obj)`, so a type-version guard keeps a cached answer valid.
pub fn uses_python_methods(rt: &Rt, obj: Value) -> bool {
    (obj.is_obj() || obj.is_kind(abi::Kind::Tuple))
        && !globals::is_native_wrapper(rt, obj)
        && super::iterators::native_kind(rt, obj).is_none()
        && Gc::<Dict>::downcast(obj).is_none()
        && !super::typed_array::is_buffer_family(obj)
        && super::js_array(rt, obj).is_none()
        && arguments::items(rt, obj).is_none()
        && !super::proxy::is_proxy(rt, obj)
        && !promise::is_promise(rt, obj)
        && bigint::integer(obj).is_none()
        && crate::generator::AnyGen::downcast(obj).is_none()
        && !is_callable(rt, obj)
        && !super::uses_class_prototype_protocol(rt, obj)
        && !super::class_prototype::reparented(rt, rt.type_of(obj))
        && !super::uses_instance_descriptors(rt, obj)
}

/// The Python tail of [`js_load_method_slow`]: a method descriptor found on the type with
/// `obj` as its receiver and no bound method allocated ([`attrs::unbound_method`]), else
/// `attribute::getattr_opt`'s value, else the JS property.
fn python_method(rt: &mut Rt, obj: Value, key: Value) -> PyResult<(Value, Value)> {
    if let Some(storage) = super::class_prototype::descriptor_storage(rt, obj)
        && let Some(prop) = properties::own(rt, storage, key)?
    {
        let callee = prop.read(rt, obj)?;
        return method_with_receiver(rt, Some(callee), obj);
    }
    let with_receiver = |method: Value| {
        (method, if binds_receiver(method) { obj } else { Value::NO_SELF })
    };
    if let Some(method) = attrs::unbound_method(rt, obj, key)? {
        return Ok((method, obj));
    }
    if let Some(value) = attribute::getattr_opt(rt, obj, key)? {
        return Ok(with_receiver(value));
    }
    let value = get_prop(rt, obj, key)?;
    Ok(if value.is_undefined() { (value, Value::NO_SELF) } else { with_receiver(value) })
}

/// `(callable, receiver)` for a method found on a dict or a proxy: a callable proxy is bound
/// to the receiver, since its `Call` slot cannot take one.
fn method_with_receiver(rt: &mut Rt, found: Option<Value>, obj: Value) -> PyResult<(Value, Value)> {
    Ok(match found {
        Some(method) if super::proxy::is_proxy(rt, method) && is_callable(rt, method) => {
            (super::proxy::bind_method(rt, method, obj)?, Value::NO_SELF)
        }
        // A native type's method descriptor (`Map.prototype.get` reached through a replaced
        // prototype) takes the receiver too, as `call_this` passes it.
        Some(method) if binds_receiver(method)
            || matches!(objects::descr::native_entry(method), Some(objects::descr::NativeEntry::Unbound { .. })) => (method, obj),
        Some(method) => (method, Value::NO_SELF),
        None => (Value::UNDEFINED, Value::NO_SELF),
    })
}

/// Whether `obj` has a Python `__getitem__`/`__setitem__` (`slot`).
fn has_slot(rt: &Rt, obj: Value, slot: Slot) -> bool {
    rt.type_of(obj).slot(slot).is_some()
}

/// Prepare a computed literal key before evaluating its property value. Ordinary property
/// reads and writes do not call this helper; they each coerce their raw key separately.
fn prepare_property_key(rt: &mut Rt, object: Value, key: Value) -> PyResult<Value> {
    if is_primitive(key)
        || super::control::is_iterator_key(rt, key)
        || symbols::is_symbol(rt, key)
        || object.is_none()
        || object.is_undefined()
        || (!is_primitive(object)
            && Gc::<Dict>::downcast(object).is_none()
            && super::js_array(rt, object).is_none()
            && !super::native_expando::accepts(rt, object)
            && (has_slot(rt, object, Slot::GetItem) || has_slot(rt, object, Slot::SetItem)))
    {
        return Ok(key);
    }
    properties::key(rt, key)
}

/// `obj[key]`.
///
/// # Errors
/// `TypeError` on `undefined`/`null`; propagates lookup errors.
pub fn js_get_elem_slow(vm: &mut VmThread, obj: Value, key: Value) -> PyResult<Value> {
    get_elem(&mut vm.rt, obj, key)
}

/// [`js_get_elem_slow`] on a runtime.
pub fn get_elem(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    if obj.is_dict() && let Some(value) = super::own_data(rt, obj, key) {
        return Ok(value);
    }
    // A symbol key on a plain object (a memo tag, a brand): none of the exotic receivers
    // [`symbol_property`] tries first applies to an exact dict, which reads its own entries
    // and then its `[[Prototype]]` chain. `@@iterator` keeps its builtin-prototype slots.
    if Gc::<Dict>::exact(obj).is_some() && symbols::is_symbol_value(key) && !super::control::is_iterator_key(rt, key) {
        // Certifies a raw-data table on the way, for the read caches' next visit.
        if let Some(Some(value)) = symbols::plain_symbol_own(rt, obj, key, true) {
            return Ok(value);
        }
        return Ok(lookup_chain(rt, obj, obj, key, true)?.unwrap_or(Value::UNDEFINED));
    }
    if super::proxy::is_proxy(rt, obj) {
        return get_prop(rt, obj, key);
    }
    if super::control::is_iterator_key(rt, key) || symbols::is_symbol(rt, key) {
        return get_prop(rt, obj, key);
    }
    if let Some(value) = super::typed_array::get_property(rt, obj, key)? {
        return Ok(value);
    }
    if let Some(items) = arguments::items(rt, obj) {
        return Ok(arguments::lookup(rt, items, key, true)?.unwrap_or(Value::UNDEFINED));
    }
    if let Some(items) = super::js_array(rt, obj) {
        if !key.is_str() && let Some(index) = canonical_index(key) {
            return Ok(lookup_array_index(rt, items, index)?.unwrap_or(Value::UNDEFINED));
        }
        return get_ordinary_prop(rt, obj, key);
    }
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        let property = properties::key(rt, key)?;
        if let Some(own) = properties::own(rt, storage, property)? {
            return own.read(rt, obj);
        }
        if !key.is_str() && is_primitive(key) && !key.is_undefined()
            && let Some(value) = dict::lookup(rt, storage, key)?
        {
            return Ok(value);
        }
        return get_prop(rt, obj, property);
    }
    if let Some(text) = Gc::<Str>::exact(obj)
        && let Some(index) = canonical_index(key)
    {
        if let Some(unit) = string::utf16_char_at(rt, text, index)? {
            return Ok(unit);
        }
        let key = if key.is_str() { key } else { integer_to_string(rt, index as i64)? };
        let proto = state_rt(rt, &JS_STRING_PROTO_KEY);
        return Ok(lookup_chain(rt, proto, obj, key, true)?.unwrap_or(Value::UNDEFINED));
    }
    if is_primitive(obj) {
        return get_ordinary_prop(rt, obj, key);
    }
    if super::native_expando::accepts(rt, obj) {
        let key = properties::key(rt, key)?;
        return get_prop(rt, obj, key);
    }
    if key.is_str() && !has_slot(rt, obj, Slot::GetItem) {
        return get_ordinary_prop(rt, obj, key);
    }
    if !has_slot(rt, obj, Slot::GetItem) {
        let key = js_to_string(rt, key)?;
        return get_ordinary_prop(rt, obj, key);
    }
    container::getitem(rt, obj, key)
}

/// `obj[key] = val`.
///
/// # Errors
/// `TypeError` on `undefined`/`null`; propagates store errors.
pub fn js_set_elem_slow(vm: &mut VmThread, obj: Value, key: Value, val: Value) -> PyResult<()> {
    set_elem(&mut vm.rt, obj, key, val)
}

/// [`js_set_elem_slow`] on a runtime.
pub fn set_elem(rt: &mut Rt, obj: Value, key: Value, val: Value) -> PyResult<()> {
    // The exact tags exclude exotic receivers and ToPropertyKey callbacks.
    if key.is_str() && let Some(target) = Gc::<Dict>::exact(obj) {
        return properties::set(rt, target, key, val);
    }
    if super::proxy::is_proxy(rt, obj) {
        return set_proxy_prop(rt, obj, key, val);
    }
    if super::control::is_iterator_key(rt, key) || symbols::is_symbol(rt, key) {
        return set_symbol_prop(rt, obj, key, val);
    }
    if super::typed_array::set_property(rt, obj, key, val)? {
        return Ok(());
    }
    if let Some(items) = arguments::items(rt, obj) {
        if !list::is_js_locked(items)
            && let Some(index) = canonical_index(key).filter(|&i| i < list::len(items))
        {
            // Before materialization all dense entries are own writable data properties.
            // SAFETY: the list still holds a value at index.
            unsafe { list::set_item_unchecked(rt, items, index, val) };
            return Ok(());
        }
        let key = properties::key(rt, key)?;
        return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, key);
            set_prop(rt, obj, key, val)
        });
    }
    if let Some(items) = super::js_array(rt, obj) {
        if let Some(index) = array_index(rt, key)? {
            if list::is_js_locked(items) {
                let key = integer_to_string(rt, index as i64)?;
                return super::array_props::set(rt, items, key, val);
            }
            return set_index(rt, items, index, val);
        }
        return set_ordinary_prop(rt, obj, key, val);
    }
    if Gc::<Dict>::downcast(obj).is_some() {
        return set_ordinary_prop(rt, obj, key, val);
    }
    if is_primitive(obj) {
        return set_ordinary_prop(rt, obj, key, val);
    }
    if super::native_expando::accepts(rt, obj) {
        let key = properties::key(rt, key)?;
        return set_prop(rt, obj, key, val);
    }
    if !has_slot(rt, obj, Slot::SetItem) {
        return set_ordinary_prop(rt, obj, key, val);
    }
    container::setitem(rt, obj, key, val)
}
