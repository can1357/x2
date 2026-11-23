//! `ECMAScript` conversions, comparisons and the slow paths of the JS opcodes.

use abi::Value;
use compiler::opflags::{
    JS_OP_ADD, JS_OP_AEQ, JS_OP_ANE, JS_OP_BITAND, JS_OP_BITOR, JS_OP_BITXOR, JS_OP_DIV,
    JS_OP_GE, JS_OP_GT, JS_OP_IN, JS_OP_INSTANCEOF, JS_OP_LE, JS_OP_LT, JS_OP_MOD, JS_OP_MUL,
    JS_OP_POW, JS_OP_SEQ, JS_OP_SHL, JS_OP_SHR, JS_OP_SNE, JS_OP_SUB, JS_OP_USHR,
    JS_UNARY_BITNOT, JS_UNARY_BOOL, JS_UNARY_NEG, JS_UNARY_NOT, JS_UNARY_POS, JS_UNARY_TOSTRING,
    JS_UNARY_TYPEOF,
};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{
    BuiltinType, Exc, Gc, PyResult, Rt, Slot, attribute, call, container, float, int, mro, repr,
};

use super::{
    JS_ARRAY_PROTO_KEY, JS_ERROR_TYPE, JS_FUNCTION_PROTO_KEY, JS_GENERATOR_PROTO_KEY,
    JS_NUMBER_PROTO_KEY, JS_OBJECT_PROTO_KEY, JS_RANGE_ERROR_TYPE, JS_REFERENCE_ERROR_TYPE,
    JS_STRING_PROTO_KEY, JS_SYNTAX_ERROR_TYPE, JS_TYPE_ERROR_TYPE, binds_receiver, call_this,
    globals, int_value, is_callable, is_proto_dict, name, new_str, number_value, proto_dict_proto,
    rust_text, state_rt, str_is, type_error, type_rt, utf16_units,
};
use crate::state::VmThread;

/// The longest prototype chain walked before giving up (guards against cycles).
const MAX_CHAIN: usize = 10_000;

// ---------------------------------------------------------------------------------------
// Conversions.
// ---------------------------------------------------------------------------------------

/// `ToInt32` of a double.
pub fn js_to_int32_f64(f: f64) -> i32 {
    if !f.is_finite() || f == 0.0 {
        return 0;
    }
    let bits = f.trunc().rem_euclid(4_294_967_296.0) as u32;
    bits as i32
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
pub const fn is_primitive(value: Value) -> bool {
    !value.is_heap() || value.is_str() || value.is_bigint()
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
    let primitive = to_primitive(rt, val, false)?;
    if is_primitive(primitive) {
        return js_to_number(rt, primitive);
    }
    Ok(f64::NAN)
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

/// `Number::toString(10)`.
pub fn number_to_text(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f == 0.0 {
        return "0".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let magnitude = f.abs();
    if (1e-7..1e21).contains(&magnitude) {
        return format!("{f}");
    }
    let text = format!("{f:e}");
    match text.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => format!("{mantissa}e+{exponent}"),
        _ => text,
    }
}

/// `ToString`, as a string value.
///
/// # Errors
/// Propagates errors of user `toString`/`valueOf` methods.
pub fn js_to_string(rt: &mut Rt, val: Value) -> PyResult<Value> {
    if val.is_str() {
        return Ok(val);
    }
    let text = match val {
        v if v.is_undefined() => "undefined".to_owned(),
        v if v.is_none() => "null".to_owned(),
        v if v.is_bool() => if v.as_bool() { "true" } else { "false" }.to_owned(),
        v if v.is_int() => v.as_int().to_string(),
        v if v.is_float() => number_to_text(v.as_f64()),
        v if v.is_bigint() => int::decimal_text(v),
        v if !v.is_heap() => return repr::to_str(rt, v),
        v => {
            let primitive = to_primitive(rt, v, true)?;
            if is_primitive(primitive) {
                return js_to_string(rt, primitive);
            }
            return repr::to_str(rt, v);
        }
    };
    new_str(rt, &text)
}

/// `ToString` as Rust text.
pub fn to_text(rt: &mut Rt, val: Value) -> PyResult<String> {
    let text = js_to_string(rt, val)?;
    Ok(Gc::<Str>::exact(text).map_or_else(String::new, rust_text))
}

/// `ToPrimitive` (`hint_string` for the string hint, else number/default).
pub fn to_primitive(rt: &mut Rt, val: Value, hint_string: bool) -> PyResult<Value> {
    if is_primitive(val) {
        return Ok(val);
    }
    let order: [&'static str; 2] = if hint_string { ["toString", "valueOf"] } else { ["valueOf", "toString"] };
    let base_exception = rt.ty(BuiltinType::BaseException);
    let is_python_object = !val.is_dict() && !val.is_list() && Gc::<Dict>::downcast(val).is_none();
    for method in order {
        let key = name(rt, method)?;
        let found = if is_python_object {
            let found = attribute::getattr_opt(rt, val, key)?;
            match found {
                Some(f) if is_callable(rt, f) => {
                    let result = call::call(rt, f, &[], Value::NONE)?;
                    if is_primitive(result) {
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
            if is_primitive(result) {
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
        return repr::to_str(rt, val);
    }
    Err(type_error(rt, "Cannot convert object to primitive value"))
}

/// `Function.prototype.toString` (a placeholder body; no source is kept).
pub fn function_text(rt: &mut Rt, func: Value) -> PyResult<Value> {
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
    let text = if val.is_undefined() {
        "undefined"
    } else if val.is_none() {
        "object"
    } else if val.is_bool() {
        "boolean"
    } else if val.is_int() || val.is_float() || val.is_bigint() {
        "number"
    } else if val.is_str() {
        "string"
    } else if !val.is_heap() {
        "undefined"
    } else if is_callable(rt, val) {
        "function"
    } else {
        "object"
    };
    name(rt, text)
}

/// `ToBoolean`.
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
    true
}

/// `===`.
pub fn js_strict_eq(a: Value, b: Value) -> bool {
    if a.is_int() && b.is_int() {
        return a == b;
    }
    if let (Some(x), Some(y)) = (number_of(a), number_of(b)) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (Gc::<Str>::exact(a), Gc::<Str>::exact(b)) {
        return string::eq(x, y);
    }
    if a.is_bigint() && b.is_bigint() {
        return int::exact_order(a, b) == Some(core::cmp::Ordering::Equal);
    }
    a == b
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
        let x = js_to_number(rt, object)?;
        return Ok(x == if primitive.as_bool() { 1.0 } else { 0.0 });
    }
    let converted = to_primitive(rt, object, false)?;
    js_abstract_eq(rt, converted, primitive)
}

/// `a < b`: `None` when either side is `NaN` after conversion.
///
/// # Errors
/// Propagates errors of user `valueOf`/`toString` methods.
pub fn js_compare_lt(rt: &mut Rt, a: Value, b: Value) -> PyResult<Option<bool>> {
    if let (Some(x), Some(y)) = (number_of(a), number_of(b)) {
        return Ok(if x.is_nan() || y.is_nan() { None } else { Some(x < y) });
    }
    let pa = to_primitive(rt, a, false)?;
    let pb = to_primitive(rt, b, false)?;
    if let (Some(x), Some(y)) = (Gc::<Str>::exact(pa), Gc::<Str>::exact(pb)) {
        let ordering = if string::unit_width(x) <= 2 && string::unit_width(y) <= 2 {
            string::compare(x, y)
        } else {
            utf16_units(x).cmp(&utf16_units(y))
        };
        return Ok(Some(ordering.is_lt()));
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

/// The JS binary operator `op` (`compiler::opflags::JS_OP_*`).
///
/// # Errors
/// Propagates conversion errors; `TypeError` for `in`/`instanceof` on non-objects.
pub fn js_binop_slow(vm: &mut VmThread, op: u32, a: Value, b: Value) -> PyResult<Value> {
    binop(&mut vm.rt, op, a, b)
}

/// [`js_binop_slow`] on a runtime.
pub fn binop(rt: &mut Rt, op: u32, a: Value, b: Value) -> PyResult<Value> {
    match op {
        JS_OP_ADD => add(rt, a, b),
        JS_OP_SUB | JS_OP_MUL | JS_OP_DIV | JS_OP_MOD | JS_OP_POW => arithmetic(rt, op, a, b),
        JS_OP_BITAND | JS_OP_BITOR | JS_OP_BITXOR | JS_OP_SHL | JS_OP_SHR => {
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
        }
        JS_OP_USHR => {
            let x = js_to_uint32(rt, a)?;
            let y = js_to_uint32(rt, b)?;
            Ok(int_value(i64::from(x >> (y & 31))))
        }
        JS_OP_SEQ => Ok(Value::from_bool(js_strict_eq(a, b))),
        JS_OP_SNE => Ok(Value::from_bool(!js_strict_eq(a, b))),
        JS_OP_AEQ => Ok(Value::from_bool(js_abstract_eq(rt, a, b)?)),
        JS_OP_ANE => Ok(Value::from_bool(!js_abstract_eq(rt, a, b)?)),
        JS_OP_LT => Ok(Value::from_bool(js_compare_lt(rt, a, b)? == Some(true))),
        JS_OP_GT => Ok(Value::from_bool(js_compare_lt(rt, b, a)? == Some(true))),
        JS_OP_LE => Ok(Value::from_bool(js_compare_lt(rt, b, a)? == Some(false))),
        JS_OP_GE => Ok(Value::from_bool(js_compare_lt(rt, a, b)? == Some(false))),
        JS_OP_IN => {
            if is_primitive(b) {
                let shown = to_text(rt, a)?;
                return Err(type_error(rt, format_args!("Cannot use 'in' operator to search for '{shown}' in a primitive")));
            }
            Ok(Value::from_bool(has_property(rt, b, a)?))
        }
        JS_OP_INSTANCEOF => Ok(Value::from_bool(instance_of(rt, a, b)?)),
        _ => Err(rt.raise(Exc::SystemError, format_args!("bad JS_BINOP operator {op}"))),
    }
}

/// `a + b`.
fn add(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    if a.is_int() && b.is_int() {
        return Ok(a.int_add(b).unwrap_or_else(|| number_value(number_of(a).unwrap_or(0.0) + number_of(b).unwrap_or(0.0))));
    }
    if let (Some(x), Some(y)) = (number_of(a), number_of(b)) {
        return Ok(Value::from_f64(x + y));
    }
    let pa = to_primitive(rt, a, false)?;
    let pb = to_primitive(rt, b, false)?;
    if pa.is_str() || pb.is_str() {
        let left = js_to_string(rt, pa)?;
        let right = js_to_string(rt, pb)?;
        let (Some(left), Some(right)) = (Gc::<Str>::exact(left), Gc::<Str>::exact(right)) else {
            return Err(rt.raise(Exc::SystemError, "ToString returned a non-string"));
        };
        return string::concat(rt, left, right);
    }
    let x = js_to_number(rt, pa)?;
    let y = js_to_number(rt, pb)?;
    let both_int_like = !pa.is_float() && !pb.is_float();
    Ok(if both_int_like { number_value(x + y) } else { Value::from_f64(x + y) })
}

/// JS `**` on doubles.
pub fn js_pow(x: f64, y: f64) -> f64 {
    if y.is_nan() || (x.abs() == 1.0 && y.is_infinite()) {
        return f64::NAN;
    }
    x.powf(y)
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
}

/// The JS unary operator `op` (`compiler::opflags::JS_UNARY_*`).
///
/// # Errors
/// Propagates conversion errors.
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
            Ok(number_value(-js_to_number(rt, val)?))
        }
        JS_UNARY_BITNOT => Ok(int_value(i64::from(!js_to_int32(rt, val)?))),
        JS_UNARY_NOT => Ok(Value::from_bool(!js_truthy(val))),
        JS_UNARY_BOOL => Ok(Value::from_bool(js_truthy(val))),
        JS_UNARY_TYPEOF => js_typeof(rt, val),
        JS_UNARY_TOSTRING => js_to_string(rt, val),
        _ => Err(rt.raise(Exc::SystemError, format_args!("bad JS_UNARY operator {op}"))),
    }
}

/// `key in obj`.
pub fn has_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<bool> {
    if let Some(items) = Gc::<List>::exact(obj) {
        if let Some(index) = array_index(rt, key)? {
            return Ok(index < list::len(items));
        }
        let key = js_to_string(rt, key)?;
        if Gc::<Str>::exact(key).is_some_and(|k| str_is(k, "length")) {
            return Ok(true);
        }
        let proto = state_rt(rt, &JS_ARRAY_PROTO_KEY);
        return Ok(chain_lookup(rt, proto, key)?.is_some());
    }
    let key = js_to_string(rt, key)?;
    if Gc::<Dict>::downcast(obj).is_some() {
        return Ok(chain_lookup(rt, obj, key)?.is_some());
    }
    Ok(attribute::getattr_opt(rt, obj, key)?.is_some())
}

/// `value instanceof ctor`.
fn instance_of(rt: &mut Rt, value: Value, ctor: Value) -> PyResult<bool> {
    if let Some(ty) = Gc::<Type>::downcast(ctor) {
        if globals::is_array_ctor(rt, ctor) {
            return Ok(value.is_list() || Gc::<List>::downcast(value).is_some());
        }
        if globals::is_object_ctor(rt, ctor) {
            return Ok(!is_primitive(value));
        }
        if is_primitive(value) {
            return Ok(false);
        }
        let actual = rt.type_of(value);
        if mro::is_subtype(actual, ty) {
            return Ok(true);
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
        for (key, builtin) in python {
            if type_rt(rt, key).is_some_and(|js| js.as_ptr() == ty.as_ptr())
                && mro::is_subtype(actual, rt.ty(builtin))
            {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if !is_callable(rt, ctor) {
        return Err(type_error(rt, "Right-hand side of 'instanceof' is not callable"));
    }
    if is_primitive(value) {
        return Ok(false);
    }
    let key = name(rt, "prototype")?;
    let Some(target) = attribute::getattr_opt(rt, ctor, key)? else {
        return Ok(false);
    };
    let mut proto = proto_dict_proto(rt, value);
    for _ in 0..MAX_CHAIN {
        if proto == target {
            return Ok(true);
        }
        if !is_proto_dict(rt, proto) {
            return Ok(proto == target);
        }
        proto = proto_dict_proto(rt, proto);
    }
    Ok(false)
}

// ---------------------------------------------------------------------------------------
// Property access.
// ---------------------------------------------------------------------------------------

/// A canonical array index from an int, an integral non-negative float or a canonical
/// decimal string; `None` for anything else.
pub fn array_index(_rt: &mut Rt, key: Value) -> PyResult<Option<usize>> {
    if key.is_int() {
        return Ok(usize::try_from(key.as_int()).ok());
    }
    if key.is_float() {
        let f = key.as_f64();
        let index = f as usize;
        return Ok((f >= 0.0 && f.fract() == 0.0 && f < 9.0e15).then_some(index));
    }
    if let Some(text) = Gc::<Str>::exact(key) {
        return Ok(index_text(text));
    }
    Ok(None)
}

/// A canonical decimal array index string (`"0"`, `"12"`, not `"01"`).
fn index_text(text: Gc<Str>) -> Option<usize> {
    let length = string::len(text);
    if length == 0 || length > 15 {
        return None;
    }
    let mut value = 0_usize;
    for (position, cp) in string::code_points(text).enumerate() {
        let digit = cp.checked_sub(u32::from(b'0')).filter(|d| *d < 10)?;
        if position == 0 && digit == 0 && length > 1 {
            return None;
        }
        value = value * 10 + digit as usize;
    }
    Some(value)
}

/// Looks `key` up in `start` and its prototype chain: own entries of each dict, the
/// `[[Prototype]]` field of `JsProtoDict`s, then `Object.prototype` after a plain dict.
/// Non-dict prototypes (classes, instances) answer through Python attribute lookup.
pub fn chain_lookup(rt: &mut Rt, start: Value, key: Value) -> PyResult<Option<Value>> {
    let object_proto = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    let mut current = start;
    for _ in 0..MAX_CHAIN {
        if current.is_none() || current.is_undefined() || current.is_unbound() {
            return Ok(None);
        }
        let Some(storage) = Gc::<Dict>::downcast(current) else {
            return attribute::getattr_opt(rt, current, key);
        };
        if let Some(value) = dict::lookup(rt, storage, key)? {
            return Ok(Some(value));
        }
        if is_proto_dict(rt, current) {
            current = proto_dict_proto(rt, current);
        } else if current == object_proto {
            return Ok(None);
        } else {
            current = object_proto;
        }
    }
    Err(type_error(rt, "Cyclic __proto__ value"))
}

/// `obj.name` for the property name string `key`.
///
/// # Errors
/// `TypeError` on `undefined`/`null`; propagates lookup errors.
pub fn js_get_prop_slow(vm: &mut VmThread, obj: Value, name: Value) -> PyResult<Value> {
    get_prop(&mut vm.rt, obj, name)
}

/// [`js_get_prop_slow`] on a runtime.
pub fn get_prop(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    let key = if key.is_str() { key } else { js_to_string(rt, key)? };
    let text = Gc::<Str>::exact(key);
    if Gc::<Dict>::downcast(obj).is_some() {
        return Ok(chain_lookup(rt, obj, key)?.unwrap_or(Value::UNDEFINED));
    }
    if let Some(items) = Gc::<List>::exact(obj) {
        if text.is_some_and(|t| str_is(t, "length")) {
            return Ok(int_value(i64::try_from(list::len(items)).unwrap_or(i64::MAX)));
        }
        if let Some(index) = text.and_then(index_text) {
            return Ok(list::item_at(items, index).unwrap_or(Value::UNDEFINED));
        }
        let proto = state_rt(rt, &JS_ARRAY_PROTO_KEY);
        return Ok(chain_lookup(rt, proto, key)?.unwrap_or(Value::UNDEFINED));
    }
    if let Some(string_value) = Gc::<Str>::exact(obj) {
        if text.is_some_and(|t| str_is(t, "length")) {
            return Ok(int_value(i64::try_from(string::utf16_len(string_value)).unwrap_or(i64::MAX)));
        }
        if let Some(index) = text.and_then(index_text) {
            return Ok(string::utf16_char_at(rt, string_value, index)?.unwrap_or(Value::UNDEFINED));
        }
        let proto = state_rt(rt, &JS_STRING_PROTO_KEY);
        return Ok(chain_lookup(rt, proto, key)?.unwrap_or(Value::UNDEFINED));
    }
    if obj.is_int() || obj.is_float() || obj.is_bigint() {
        let proto = state_rt(rt, &JS_NUMBER_PROTO_KEY);
        return Ok(chain_lookup(rt, proto, key)?.unwrap_or(Value::UNDEFINED));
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
    if crate::generator::AnyGen::downcast(obj).is_some() {
        let proto = state_rt(rt, &JS_GENERATOR_PROTO_KEY);
        if let Some(value) = chain_lookup(rt, proto, key)? {
            return Ok(value);
        }
    }
    if let Some(value) = attribute::getattr_opt(rt, obj, key)? {
        return Ok(value);
    }
    if let Some(func) = Gc::<crate::function::Function>::exact(obj)
        && let Some(t) = text
    {
        if str_is(t, "length") {
            let code = func.code();
            let hidden_this = usize::from(
                code.has_flags(compiler::CodeFlags::JS_THIS)
                    || code.has_flags(compiler::CodeFlags::METHOD),
            );
            let arity = code.argcount().saturating_sub(hidden_this);
            return Ok(int_value(i64::try_from(arity).unwrap_or(i64::MAX)));
        }
        if str_is(t, "name") {
            return Ok(func.field(crate::function::FunctionField::Name));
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
    Ok(Value::UNDEFINED)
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
    let key = if key.is_str() { key } else { js_to_string(rt, key)? };
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        return dict::setitem(rt, storage, key, val);
    }
    let text = Gc::<Str>::exact(key);
    if let Some(items) = Gc::<List>::exact(obj) {
        if text.is_some_and(|t| str_is(t, "length")) {
            let length = js_to_number(rt, val)?;
            if !(length >= 0.0 && length.fract() == 0.0 && length < 4_294_967_296.0) {
                return Err(super::range_error(rt, "Invalid array length"));
            }
            let length = length as usize;
            return resize_list(rt, items, length);
        }
        if let Some(index) = text.and_then(index_text) {
            return set_index(rt, items, index, val);
        }
        return Ok(());
    }
    if obj.is_none() || obj.is_undefined() {
        let shown = text.map_or_else(String::new, rust_text);
        let what = if obj.is_none() { "null" } else { "undefined" };
        return Err(type_error(rt, format_args!("Cannot set properties of {what} (setting '{shown}')")));
    }
    if is_primitive(obj) {
        return Ok(());
    }
    attribute::setattr(rt, obj, key, val)
}

/// Truncates `items` to `length` or pads it with `undefined`.
pub fn resize_list(rt: &mut Rt, items: Gc<List>, length: usize) -> PyResult<()> {
    let current = list::len(items);
    if length <= current {
        list::truncate(items, length);
        return Ok(());
    }
    for _ in current..length {
        list::append(rt, items, Value::UNDEFINED)?;
    }
    Ok(())
}

/// `items[index] = val`, growing with `undefined` past the end.
pub fn set_index(rt: &mut Rt, items: Gc<List>, index: usize, val: Value) -> PyResult<()> {
    let length = list::len(items);
    if index < length {
        return list::setitem(rt, items, int_value(i64::try_from(index).unwrap_or(i64::MAX)), val);
    }
    if index > 1 << 32 {
        return Err(super::range_error(rt, "Invalid array length"));
    }
    resize_list(rt, items, index)?;
    list::append(rt, items, val)
}

/// `obj.name` as a method: `(callable, receiver)`, `receiver` being `NO_SELF` when the
/// callee does not take `this`.
///
/// # Errors
/// `TypeError` on `undefined`/`null`; propagates lookup errors.
pub fn js_load_method_slow(vm: &mut VmThread, obj: Value, name: Value) -> PyResult<(Value, Value)> {
    let rt = &mut vm.rt;
    let key = if name.is_str() { name } else { js_to_string(rt, name)? };
    let with_receiver = |found: Option<Value>| match found {
        Some(method) if binds_receiver(method) => (method, obj),
        Some(method) => (method, Value::NO_SELF),
        None => (Value::UNDEFINED, Value::NO_SELF),
    };
    if Gc::<Dict>::downcast(obj).is_some() {
        return Ok(with_receiver(chain_lookup(rt, obj, key)?));
    }
    let proto_key = if obj.is_list() {
        Some(&JS_ARRAY_PROTO_KEY)
    } else if obj.is_str() {
        Some(&JS_STRING_PROTO_KEY)
    } else if obj.is_int() || obj.is_float() || obj.is_bigint() {
        Some(&JS_NUMBER_PROTO_KEY)
    } else {
        None
    };
    if let Some(proto_key) = proto_key {
        let proto = state_rt(rt, proto_key);
        return Ok(with_receiver(chain_lookup(rt, proto, key)?));
    }
    if obj.is_none() || obj.is_undefined() || !obj.is_heap() {
        let value = get_prop(rt, obj, key)?;
        return Ok(with_receiver(Some(value)));
    }
    if crate::generator::AnyGen::downcast(obj).is_some() {
        let proto = state_rt(rt, &JS_GENERATOR_PROTO_KEY);
        if let Some(method) = chain_lookup(rt, proto, key)? {
            return Ok(with_receiver(Some(method)));
        }
    }
    if is_callable(rt, obj) && Gc::<Type>::downcast(obj).is_none() {
        let proto = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
        if let Some(method) = chain_lookup(rt, proto, key)? {
            return Ok(with_receiver(Some(method)));
        }
    }
    if let Some(value) = attribute::getattr_opt(rt, obj, key)? {
        Ok((value, Value::NO_SELF))
    } else {
        let value = get_prop(rt, obj, key)?;
        Ok(if value.is_undefined() {
            (value, Value::NO_SELF)
        } else {
            with_receiver(Some(value))
        })
    }
}

/// Whether `obj` has a Python `__getitem__`/`__setitem__` (`slot`).
fn has_slot(rt: &Rt, obj: Value, slot: Slot) -> bool {
    rt.type_of(obj).slot(slot).is_some()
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
    if let Some(items) = Gc::<List>::exact(obj) {
        if key.is_int() {
            return Ok(usize::try_from(key.as_int()).ok().and_then(|i| list::item_at(items, i)).unwrap_or(Value::UNDEFINED));
        }
        if let Some(index) = array_index(rt, key)? {
            return Ok(list::item_at(items, index).unwrap_or(Value::UNDEFINED));
        }
        return get_prop(rt, obj, key);
    }
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        let text = js_to_string(rt, key)?;
        if let Some(value) = dict::lookup(rt, storage, text)? {
            return Ok(value);
        }
        if !key.is_str() && is_primitive(key) && !key.is_undefined()
            && let Some(value) = dict::lookup(rt, storage, key)?
        {
            return Ok(value);
        }
        return get_prop(rt, obj, text);
    }
    if let Some(text) = Gc::<Str>::exact(obj) {
        if let Some(index) = array_index(rt, key)? {
            return Ok(string::utf16_char_at(rt, text, index)?.unwrap_or(Value::UNDEFINED));
        }
        if key.is_int() {
            return Ok(Value::UNDEFINED);
        }
        return get_prop(rt, obj, key);
    }
    if is_primitive(obj) {
        return get_prop(rt, obj, key);
    }
    if key.is_str() && !has_slot(rt, obj, Slot::GetItem) {
        return get_prop(rt, obj, key);
    }
    if !has_slot(rt, obj, Slot::GetItem) {
        let key = js_to_string(rt, key)?;
        return get_prop(rt, obj, key);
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
    if let Some(items) = Gc::<List>::exact(obj) {
        if let Some(index) = array_index(rt, key)? {
            return set_index(rt, items, index, val);
        }
        if key.is_int() {
            return Ok(());
        }
        return set_prop(rt, obj, key, val);
    }
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        let text = js_to_string(rt, key)?;
        return dict::setitem(rt, storage, text, val);
    }
    if is_primitive(obj) {
        return set_prop(rt, obj, key, val);
    }
    if !has_slot(rt, obj, Slot::SetItem) {
        return set_prop(rt, obj, key, val);
    }
    container::setitem(rt, obj, key, val)
}
