//! The JS globals dict: `console`, `Math`, the `Object`/`Array`/`String`/`Number`/`Boolean`
//! constructors, the `Error` family, `parseInt`/`parseFloat`/`isNaN`/`isFinite`.

use core::fmt::Write as _;

use abi::Value;
use compiler::CodeFlags;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeobj::Type;
use objects::{
    BuiltinType, Gc, Intrinsic, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet,
    TypeFlags, attribute, attrs, call, mro, int, repr, typeops,
};

use super::collections::{self, Cursor, is_map, is_set};
use super::regexp::{is_regexp, regexp_type};
use super::proxy;
use super::ops_helpers::{
    get_prop, is_js_space, is_primitive, number_of, set_prop, to_text,
};
use super::callback::{Callback, Pure};
use super::{properties, protos::has_own};
use super::{
    JS_ARRAY_PROTO_KEY, JS_ERROR_TYPE, JS_MAP_TYPE, JS_NUMBER_PROTO_KEY,
    JS_OBJECT_PROTO_KEY, JS_RANGE_ERROR_TYPE, JS_REFERENCE_ERROR_TYPE, JS_SET_TYPE,
    JS_STRING_PROTO_KEY, JS_SYNTAX_ERROR_TYPE, JS_TYPE_ERROR_TYPE, TypeKey, add_natives, arg,
    from_utf16, int_value, is_callable, js_to_number, js_to_string, js_to_uint32,
    js_truthy, name, new_str, number_value, own_keys, put, range_error, registered, rust_text,
    state_rt, string_keys, type_error, type_namespace, type_rt,
};
use crate::native::predicates;
use crate::state::VmThread;

/// Interned `stdout`, `stderr` and `write`, in that order.
static CONSOLE_NAMES: super::StateKey = super::StateKey::new("js.console.names");
/// Whether the console colors standard output and standard error ([`console_colors`]).
static CONSOLE_COLORS: [super::StateKey; 2] = [
    super::StateKey::new("js.console.colors.stdout"),
    super::StateKey::new("js.console.colors.stderr"),
];

/// `Object` (the constructor class).
pub(super) static JS_OBJECT_CTOR: TypeKey = TypeKey::new("js.Object");
/// `Array` (the constructor class).
static JS_ARRAY_CTOR: TypeKey = TypeKey::new("js.Array");
/// `String` (the constructor class).
pub(super) static JS_STRING_CTOR: TypeKey = TypeKey::new("js.String");
/// `Number` (the constructor class).
static JS_NUMBER_CTOR: TypeKey = TypeKey::new("js.Number");
/// `Boolean` (the constructor class).
static JS_BOOLEAN_CTOR: TypeKey = TypeKey::new("js.Boolean");

/// A native function of the globals: no receiver, any number of arguments.
const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// A static method of a constructor class.
const fn static_fn(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::static_method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// A constructor's `__new__` (receives the class, then the arguments).
const fn constructor(f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// Whether `ctor` is the JS `Array` class.
pub fn is_array_ctor(rt: &Rt, ctor: Value) -> bool {
    type_rt(rt, &JS_ARRAY_CTOR).is_some_and(|ty| ty.value(rt) == ctor)
}

/// Whether calling this exact class still dispatches to the intrinsic String constructor.
/// Traces using this predicate must guard the class and metaclass versions at runtime.
pub fn builtin_string_conversion(rt: &Rt, class: Gc<Type>) -> bool {
    type_rt(rt, &JS_STRING_CTOR) == Some(class)
        && typeops::direct_construct(rt, class).is_some()
        && class.slot(objects::Slot::New).and_then(objects::descr::native_def)
            .is_some_and(|def| core::ptr::eq(def, &STRING_STATICS[0]))
}

/// `String(...)` on the intrinsic class as a [`typeops::DirectConstruct`], for a call site
/// that guards what [`builtin_string_conversion`] tested. The result is a primitive string,
/// never an instance of the class, so no `__init__` step follows the conversion.
pub fn string_conversion(rt: &mut Rt, _: Gc<Type>, args: &[Value]) -> PyResult<Value> {
    string_of(rt, args, false)
}

/// Whether `ctor` is the JS `Object` class.
pub fn is_object_ctor(rt: &Rt, ctor: Value) -> bool {
    type_rt(rt, &JS_OBJECT_CTOR).is_some_and(|ty| ty.value(rt) == ctor)
}

/// Creates the globals dict (the prototypes and collection types already exist).
pub fn install(vm: &mut VmThread) -> PyResult<Value> {
    let globals_value = dict::new(&mut vm.rt)?;
    let globals = Gc::<Dict>::exact(globals_value).expect("fresh dict");
    // Class lowering (`__build_class__`, `super`, decorators) uses these Python builtins.
    let python = vm.builtins();
    if let Some(python) = Gc::<Dict>::downcast(python) {
        for key in ["__build_class__", "super", "property", "staticmethod", "classmethod"] {
            let key = name(&mut vm.rt, key)?;
            if let Some(value) = dict::lookup(&mut vm.rt, python, key)? {
                dict::setitem(&mut vm.rt, globals, key, value)?;
            }
        }
    }
    let rt = &mut vm.rt;
    put(rt, globals, "undefined", Value::UNDEFINED)?;
    put(rt, globals, "NaN", Value::from_f64(f64::NAN))?;
    put(rt, globals, "Infinity", Value::from_f64(f64::INFINITY))?;
    put(rt, globals, "globalThis", globals_value)?;
    put(rt, globals, "global", globals_value)?;
    add_natives(rt, globals, GLOBAL_FUNCTIONS)?;

    let console = dict::new(rt)?;
    add_natives(rt, Gc::<Dict>::exact(console).expect("fresh dict"), CONSOLE_FUNCTIONS)?;
    put(rt, globals, "console", console)?;
    let keys = [name(rt, "stdout")?, name(rt, "stderr")?, name(rt, "write")?];
    let console_names = tuple::from_slice(rt, &keys)?;
    super::vm_of(rt).set_state(&CONSOLE_NAMES, console_names);

    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x7F4A_7C15, |d| d.subsec_nanos() ^ (d.as_secs() as u32));
    set_random_seed(rt, seed);
    let math = dict::new(rt)?;
    put(rt, globals, "Math", math)?;
    let math_dict = Gc::<Dict>::exact(math).expect("fresh dict");
    add_natives(rt, math_dict, MATH_FUNCTIONS)?;
    properties::hide_entries(rt, math_dict)?;
    let constant = properties::Attributes { writable: false, enumerable: false, configurable: false };
    for (key, value) in [
        ("PI", core::f64::consts::PI),
        ("E", core::f64::consts::E),
        ("LN2", core::f64::consts::LN_2),
        ("LN10", core::f64::consts::LN_10),
        ("LOG2E", core::f64::consts::LOG2_E),
        ("LOG10E", core::f64::consts::LOG10_E),
        ("SQRT2", core::f64::consts::SQRT_2),
        ("SQRT1_2", core::f64::consts::FRAC_1_SQRT_2),
    ] {
        let key = name(rt, key)?;
        properties::install_data(rt, math_dict, key, Value::from_f64(value), constant)?;
    }

    let json = super::json::install(rt)?;
    put(rt, globals, "JSON", json)?;

    install_constructors(rt, globals)?;
    install_errors(rt, globals)?;
    for (key, ty) in [("Map", &JS_MAP_TYPE), ("Set", &JS_SET_TYPE)] {
        let ty = registered(rt, ty)?;
        let class = ty.value(rt);
        put(rt, globals, key, class)?;
    }
    let regexp = regexp_type(rt)?.value(rt);
    put(rt, globals, "RegExp", regexp)?;
    Ok(globals_value)
}

/// How a constructor class's instances are laid out.
#[derive(Clone, Copy)]
enum Instances {
    /// Ordinary objects: `class X extends C` makes plain class instances.
    Ordinary,
    /// Primitive wrapper objects (`new String(s)`) with the wrapped value in field
    /// [`WRAPPED`]; subclass instances carry it too.
    Wrapper,
    /// `Array`: the class is a `list` subtype, so `class X extends Array` makes lists.
    Array,
}

/// A primitive wrapper's private data, before its ordinary own-property field.
const WRAPPED: u32 = 0;

static JS_BIGINT_WRAPPER: TypeKey = TypeKey::new("js.BigInt.wrapper");
static JS_SYMBOL_WRAPPER: TypeKey = TypeKey::new("js.Symbol.wrapper");
static JS_STRING_PROTO_DATA: super::StateKey = super::StateKey::new("js.String.prototype.data");

/// Registers the object layout used by `ToObject` for the non-constructable primitives.
fn install_non_constructor_wrappers(rt: &mut Rt) -> PyResult<()> {
    let base = rt.ty(BuiltinType::Object);
    let mut layout = base.layout();
    layout.fields += 1;
    for (key, name) in [(&JS_BIGINT_WRAPPER, "BigIntObject"), (&JS_SYMBOL_WRAPPER, "SymbolObject")] {
        let ty = super::native_expando::new_type(rt, &typeops::StaticTypeSpec {
            name, module: "js", doc: None, layout,
            flags: TypeFlags::DISALLOW_INSTANTIATION, methods: &[],
        }, &[base])?;
        super::vm_of(rt).register_type(key, ty);
    }
    Ok(())
}

/// Creates a constructor class and adds it to the globals with its `prototype`.
fn constructor_class(
    rt: &mut Rt,
    globals: Gc<Dict>,
    key: &'static TypeKey,
    class_name: &'static str,
    methods: &'static [MethodDef],
    proto: Option<&'static super::StateKey>,
    instances: Instances,
) -> PyResult<Gc<Type>> {
    let base = rt.ty(if matches!(instances, Instances::Array) { BuiltinType::List } else { BuiltinType::Object });
    let mut layout = base.layout();
    if matches!(instances, Instances::Wrapper) {
        // Primitive payload precedes the ordinary own-property field.
        layout.fields += 1;
    }
    let create = if matches!(instances, Instances::Wrapper) {
        super::native_expando::new_type
    } else {
        typeops::new_static_type
    };
    let ty = create(
        rt,
        &typeops::StaticTypeSpec {
            name: class_name,
            module: "js",
            doc: None,
            layout,
            flags: TypeFlags::BASE_TYPE,
            methods,
        },
        &[base],
    )?;
    super::vm_of(rt).register_type(key, ty);
    if let Some(proto) = proto {
        let proto = state_rt(rt, proto);
        put(rt, type_namespace(ty), "prototype", proto)?;
    }
    let class = ty.value(rt);
    put(rt, globals, class_name, class)?;
    Ok(ty)
}

/// `Object`, `Array`, `String`, `Number`, `Boolean`.
fn install_constructors(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    install_non_constructor_wrappers(rt)?;
    let empty = new_str(rt, "")?;
    super::vm_of(rt).set_state(&JS_STRING_PROTO_DATA, empty);
    let string_proto = Gc::<Dict>::exact(state_rt(rt, &JS_STRING_PROTO_KEY)).expect("installed String.prototype");
    put(rt, string_proto, "length", int_value(0))?;
    use Instances::{Array, Ordinary, Wrapper};
    constructor_class(rt, globals, &JS_OBJECT_CTOR, "Object", OBJECT_STATICS, Some(&JS_OBJECT_PROTO_KEY), Ordinary)?;
    constructor_class(rt, globals, &JS_ARRAY_CTOR, "Array", ARRAY_STATICS, Some(&JS_ARRAY_PROTO_KEY), Array)?;
    constructor_class(rt, globals, &JS_STRING_CTOR, "String", STRING_STATICS, Some(&JS_STRING_PROTO_KEY), Wrapper)?;
    let number =
        constructor_class(rt, globals, &JS_NUMBER_CTOR, "Number", NUMBER_STATICS, Some(&JS_NUMBER_PROTO_KEY), Wrapper)?;
    let boolean_proto = dict::new(rt)?;
    add_natives(rt, Gc::<Dict>::exact(boolean_proto).expect("fresh dict"), BOOLEAN_METHODS)?;
    super::vm_of(rt).set_state(&JS_BOOLEAN_PROTO_KEY, boolean_proto);
    constructor_class(rt, globals, &JS_BOOLEAN_CTOR, "Boolean", BOOLEAN_STATICS, Some(&JS_BOOLEAN_PROTO_KEY), Wrapper)?;
    let namespace = type_namespace(number);
    for (key, value) in [
        ("MAX_SAFE_INTEGER", 9_007_199_254_740_991.0),
        ("MIN_SAFE_INTEGER", -9_007_199_254_740_991.0),
        ("MAX_VALUE", f64::MAX),
        ("MIN_VALUE", 5e-324),
        ("EPSILON", f64::EPSILON),
        ("NaN", f64::NAN),
        ("POSITIVE_INFINITY", f64::INFINITY),
        ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
    ] {
        put(rt, namespace, key, Value::from_f64(value))?;
    }
    for key in ["parseInt", "parseFloat"] {
        let key_value = name(rt, key)?;
        if let Some(function) = dict::lookup(rt, globals, key_value)? {
            dict::setitem(rt, namespace, key_value, function)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Global functions.
// ---------------------------------------------------------------------------------------

pub(super) static GLOBAL_FUNCTIONS: &[MethodDef] = &[
    function("parseInt", parse_int).with_js_length(2),
    function("parseFloat", parse_float).with_js_length(1),
    predicates::is_nan::JS.as_intrinsic(Intrinsic::IsNan),
    predicates::is_finite::JS.as_intrinsic(Intrinsic::IsFinite),
];

/// `parseInt(string, radix)`.
fn parse_int(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let radix = arg(args, 1);
    if value.is_int() && parse_int_decimal_radix(radix) {
        return Ok(value);
    }
    let text = js_to_string(rt, value)?;
    let radix = super::js_to_int32(rt, radix)?;
    Ok(parse_int_string(Gc::<Str>::exact(text).expect("ToString returns a string"), radix))
}

/// Whether the primitive radix lets `parseInt` return the immediate Number unchanged.
#[inline]
pub const fn parse_int_decimal_radix(radix: Value) -> bool {
    radix.is_undefined() || (radix.is_int() && matches!(radix.as_int() as i32, 0 | 10))
}

/// `parseInt` on a string and a radix already converted by `ToInt32`.
#[inline]
pub fn parse_int_string(text: Gc<Str>, radix: i32) -> Value {
    if radix != 0 && !(2..=36).contains(&radix) {
        return Value::from_f64(f64::NAN);
    }
    let radix = radix as u32;
    if let Some(units) = string::narrow_units(&text) {
        parse_int_units(units, radix, |digits| {
            std::str::from_utf8(digits).expect("ASCII digits").parse().expect("nonempty digit prefix")
        })
    } else if let Some(units) = string::ucs2_units(&text) {
        parse_int_units(units, radix, wide_decimal)
    } else {
        parse_int_units(string::ucs4_units(&text).expect("string units"), radix, wide_decimal)
    }
}

/// Reparse large decimals with correct rounding rather than accumulating rounded digits.
fn wide_decimal<T: Copy + Into<u32>>(digits: &[T]) -> f64 {
    let first = digits.iter().position(|&unit| unit.into() != u32::from(b'0')).expect("large decimal");
    let digits = &digits[first..];
    let mut ascii = [0; 309];
    let Some(bytes) = ascii.get_mut(..digits.len()) else { return f64::INFINITY };
    for (out, &digit) in bytes.iter_mut().zip(digits) {
        *out = digit.into() as u8;
    }
    std::str::from_utf8(bytes).expect("ASCII digits").parse().expect("nonempty digit prefix")
}

const fn digit(unit: u32) -> u32 {
    match unit {
        48..=57 => unit - 48,
        65..=90 => unit - 55,
        97..=122 => unit - 87,
        _ => u32::MAX,
    }
}

fn parse_int_units<T: Copy + Into<u32>>(
    mut units: &[T], mut radix: u32, decimal: impl FnOnce(&[T]) -> f64,
) -> Value {
    while units.first().is_some_and(|&unit| char::from_u32(unit.into()).is_some_and(is_js_space)) {
        units = &units[1..];
    }
    let sign = units.first().map(|&unit| unit.into());
    let negative = sign == Some(u32::from(b'-'));
    if negative || sign == Some(u32::from(b'+')) {
        units = &units[1..];
    }
    if matches!(radix, 0 | 16) && let [zero, x, rest @ ..] = units
        && (*zero).into() == u32::from(b'0') && (*x).into() | 32 == u32::from(b'x')
    {
        units = rest;
        radix = 16;
    }
    if radix == 0 {
        radix = 10;
    }

    let mut length = 0;
    let mut number = 0.0;
    let base = f64::from(radix);
    if radix == 10 {
        let small_result = |n: i64, length| {
            if length == 0 { Value::from_f64(f64::NAN) }
            else if negative && n == 0 { Value::from_f64(-0.0) }
            else { int_value(if negative { -n } else { n }) }
        };
        let mut small = 0_i64;
        for &unit in units.iter().take(15) {
            let digit = unit.into().wrapping_sub(u32::from(b'0'));
            if digit >= 10 {
                return small_result(small, length);
            }
            small = small * 10 + i64::from(digit);
            length += 1;
        }
        if length == units.len() {
            return small_result(small, length);
        }
        number = small as f64;
    }
    while let Some(&unit) = units.get(length) {
        let digit = digit(unit.into());
        if digit >= radix {
            break;
        }
        number = number * base + f64::from(digit);
        length += 1;
    }
    if length == 0 {
        return Value::from_f64(f64::NAN);
    }
    if number >= 9_007_199_254_740_992.0 {
        let digits = &units[..length];
        if radix == 10 {
            number = decimal(digits);
        } else if radix.is_power_of_two() {
            // Power-of-two radices round at the high end of the mantissa.
            number = 0.0;
            let mut place = 1.0_f64;
            for &unit in digits.iter().rev() {
                let digit = digit(unit.into());
                if digit != 0 {
                    number += f64::from(digit) * place;
                }
                place *= base;
            }
        }
    }
    number_value(if negative { -number } else { number })
}

/// The longest prefix of `text` that is a `StrDecimalLiteral`, parsed.
pub fn parse_float_text(text: &str) -> f64 {
    let text = text.trim_start_matches(is_js_space);
    let (sign, body) = match text.as_bytes().first() {
        Some(b'-') => (-1.0, &text[1..]),
        Some(b'+') => (1.0, &text[1..]),
        _ => (1.0, text),
    };
    if body.starts_with("Infinity") {
        return sign * f64::INFINITY;
    }
    let bytes = body.as_bytes();
    let mut end = 0;
    let mut digits = 0;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
        digits += 1;
    }
    if end < bytes.len() && bytes[end] == b'.' {
        end += 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return f64::NAN;
    }
    if end < bytes.len() && (bytes[end] == b'e' || bytes[end] == b'E') {
        let mut exp_end = end + 1;
        if exp_end < bytes.len() && (bytes[exp_end] == b'+' || bytes[exp_end] == b'-') {
            exp_end += 1;
        }
        let exp_digits_start = exp_end;
        while exp_end < bytes.len() && bytes[exp_end].is_ascii_digit() {
            exp_end += 1;
        }
        if exp_end > exp_digits_start {
            end = exp_end;
        }
    }
    sign * body[..end].parse::<f64>().unwrap_or(f64::NAN)
}

/// `parseFloat(string)`.
pub(super) fn parse_float(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = to_text(rt, arg(args, 0))?;
    Ok(Value::from_f64(parse_float_text(&text)))
}

// ---------------------------------------------------------------------------------------
// console.
// ---------------------------------------------------------------------------------------

static CONSOLE_FUNCTIONS: &[MethodDef] = &[
    function("log", console_log),
    function("info", console_log),
    function("debug", console_log),
    function("error", console_error),
    function("warn", console_error),
    function("trace", console_error),
    function("assert", console_assert),
    function("dir", console_dir),
    function("table", console_table),
];

/// `sys.<key>`: the module's own entry when `sys` is a plain module (whose type defines no
/// such attribute, so its namespace decides), else the full attribute protocol.
fn sys_stream(rt: &mut Rt, sys: Value, key: Value) -> PyResult<Option<Value>> {
    if rt.is_exact(sys, BuiltinType::Module)
        && let Some(module) = Gc::<crate::module::Module>::downcast(sys)
        && let Some(name) = Gc::<Str>::exact(key)
        && let Some(found) = dict::get_str(crate::module::namespace(module), name)
        && !crate::import::is_lazy(found)
    {
        return Ok(Some(found));
    }
    attribute::getattr_opt(rt, sys, key)
}

/// The method descriptor `target.<key>` would bind, for a receiver whose own `__dict__`
/// does not shadow it (a text stream whose dict holds `mode`): its type reads attributes
/// generically and its MRO gives a builtin method, which the call runs with `target` as
/// `self` instead of binding it. `None` sends the caller to the attribute protocol.
fn unshadowed_method(rt: &Rt, target: Value, key: Value) -> Option<Value> {
    let name = Gc::<Str>::exact(key)?;
    let ty = rt.type_of(target);
    if ty.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE)
        || ty.has_flags(TypeFlags::HAS_GETATTR)
        || !attribute::uses_generic_getattribute(rt, ty)
        || attrs::key_index(ty, name).is_some()
    {
        return None;
    }
    let found = mro::lookup_cached(rt, ty, name)?;
    let kind = rt.type_of(found);
    if kind.has_flags(TypeFlags::HEAP_TYPE)
        || !kind.has_flags(TypeFlags::IMMUTABLE)
        || !rt.has_type_flags(found, TypeFlags::METHOD_DESCRIPTOR)
        || objects::slots::is_data_descriptor(rt, found)
    {
        return None;
    }
    match attrs::existing_dict(rt, target) {
        Some(own) => matches!(dict::lookup_fast(rt, own, key), Some(None)).then_some(found),
        None => Some(found),
    }
}

/// Writes `line` to `sys.<stream>`: straight to the underlying descriptor when
/// [`crate::program::STDIO_WRITE`] accepts the stream (flushing what the stream holds first),
/// else through `stream.write`.
fn write_stream(rt: &mut Rt, fd: i64, line: &str) -> PyResult<()> {
    let sys = super::vm_of(rt).interpreter().sys_module();
    let names = Gc::<Tuple>::exact(state_rt(rt, &CONSOLE_NAMES)).expect("console names installed");
    let key = tuple::item(names, usize::from(fd == STDERR));
    let Some(target) = sys_stream(rt, sys, key)? else {
        return Ok(());
    };
    if target.is_none() {
        return Ok(());
    }
    if let Some(direct) = crate::program::STDIO_WRITE.get()
        && let Some(written) = direct(rt, target, line.as_bytes())
    {
        return written;
    }
    let write_key = tuple::item(names, 2);
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, target);
        let (write, has_receiver) = match unshadowed_method(rt, target, write_key) {
            Some(function) => (function, true),
            None => (attribute::getattr(rt, target, write_key)?, false),
        };
        roots.set(1, write);
        let text = if line.is_ascii() { string::from_latin1(rt, line.as_bytes())? } else { new_str(rt, line)? };
        if has_receiver {
            call::call_method_value(rt, write, target, &[text], Value::NONE)?;
        } else {
            call::call(rt, write, &[text], Value::NONE)?;
        }
        Ok(())
    })
}

/// `writeStdio(stream, chunk)` (`internal:modules`): writes the string (as UTF-8, a lone
/// surrogate as U+FFFD) or the bytes of the `ArrayBufferView` `chunk` straight to the
/// descriptor under the Python text stream `stream` ([`crate::program::STDIO_WRITE`]) for
/// `process.stdout.write`/`process.stderr.write`: `true` once written, `false` when `stream`
/// declines or `chunk` is neither, for the caller to write through `stream`.
pub(super) fn write_stdio(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (stream, chunk) = (arg(args, 0), arg(args, 1));
    let Some(direct) = crate::program::STDIO_WRITE.get() else {
        return Ok(Value::FALSE);
    };
    // A copy: writing out what `stream` holds first may run Python, which may collect.
    let data = if let Some(text) = Gc::<Str>::exact(chunk) {
        match string::narrow_units(&text).filter(|_| string::is_ascii(text)) {
            Some(bytes) => bytes.to_vec(),
            None => rust_text(text).into_bytes(),
        }
    } else if let Some((start, length)) = super::buffers::view_bytes(&chunk) {
        // SAFETY: `view_bytes` gives the live view's window, read before anything runs.
        unsafe { core::slice::from_raw_parts(start, length) }.to_vec()
    } else {
        return Ok(Value::FALSE);
    };
    match direct(rt, stream, &data) {
        Some(written) => written.map(|()| Value::TRUE),
        None => Ok(Value::FALSE),
    }
}

/// The file descriptors of the console's streams, which decide its colors.
const STDOUT: i64 = 1;
const STDERR: i64 = 2;

/// Whether the console colors what it writes to `fd` (1 or 2), decided on first need and kept
/// for the process: Bun's `Output::enable_ansi_colors_*` over `process.env`, `FORCE_COLOR`
/// (set, and neither `"0"` nor `"false"`) first, then `NO_COLOR`, then whether `fd` is a
/// terminal.
fn console_colors(rt: &mut Rt, fd: i64) -> PyResult<bool> {
    let key = &CONSOLE_COLORS[usize::from(fd == STDERR)];
    let cached = state_rt(rt, key);
    if !cached.is_unbound() {
        return Ok(cached.as_bool());
    }
    let globals = super::builtins_dict(super::vm_of(rt))?;
    let colors = abi::rooted(rt, 1, |rt, roots| {
        let key = name(rt, "process")?;
        let process = get_prop(rt, globals, key)?;
        roots.set(0, process);
        let key = name(rt, "env")?;
        let env = get_prop(rt, process, key)?;
        roots.set(0, env);
        let flag = |rt: &mut Rt, variable: &'static str| -> PyResult<bool> {
            let key = name(rt, variable)?;
            let value = get_prop(rt, env, key)?;
            Ok(!value.is_undefined()
                && !Gc::<Str>::exact(value)
                    .is_some_and(|text| super::str_is(text, "0") || super::str_is(text, "false")))
        };
        if flag(rt, "FORCE_COLOR")? {
            return Ok(true);
        }
        if flag(rt, "NO_COLOR")? {
            return Ok(false);
        }
        use std::io::IsTerminal as _;
        Ok(if fd == STDERR {
            std::io::stderr().is_terminal()
        } else {
            std::io::stdout().is_terminal()
        })
    })?;
    super::vm_of(rt).set_state(key, Value::from_bool(colors));
    Ok(colors)
}

/// Calls the `internal:bun/inspect` export `export` (Bun's console formatter) and returns
/// the text it formats.
fn console_formatter(rt: &mut Rt, export: &'static str, args: &[Value]) -> PyResult<String> {
    let module = super::library::load(super::vm_of(rt), "internal:bun/inspect")?;
    let key = name(rt, export)?;
    let function = attribute::getattr(rt, module, key)?;
    let text = super::call_this(rt, function, Value::UNDEFINED, args)?;
    Ok(Gc::<Str>::exact(text).map_or_else(String::new, rust_text))
}

/// Appends the text of an exact string; `None` for a lone surrogate, which Rust text cannot
/// hold (Bun's formatter writes it).
fn push_text(line: &mut String, text: Gc<Str>) -> Option<()> {
    if string::is_ascii(text)
        && let Some(units) = string::narrow_units(&text)
    {
        // SAFETY: the immutable string has the ASCII flag set.
        line.push_str(unsafe { core::str::from_utf8_unchecked(units) });
        return Some(());
    }
    line.reserve(string::len(text));
    for point in string::code_points(text) {
        line.push(char::from_u32(point)?);
    }
    Some(())
}

/// Whether `value` prints at the top level of the console as [`push_console_value`] spells
/// it: a number, a boolean, `null` or `undefined`.
fn is_console_primitive(value: Value) -> bool {
    value.is_int() || value.is_float() || value.is_bool() || value.is_none() || value.is_undefined()
}

/// Appends what Bun's formatter prints for a [`is_console_primitive`] value without colors
/// (`-0` keeps its sign).
fn push_console_value(line: &mut String, value: Value) {
    if value.is_float() && value.as_f64() == 0.0 && value.as_f64().is_sign_negative() {
        line.push_str("-0");
    } else {
        push_to_string(line, value);
    }
}

/// Appends `ToString(value)` of a [`is_console_primitive`] value.
fn push_to_string(line: &mut String, value: Value) {
    if value.is_int() {
        let _ = write!(line, "{}", value.as_int());
    } else if value.is_float() {
        line.push_str(super::ops_helpers::number_text(value.as_f64(), &mut [0; 64]));
    } else if value.is_bool() {
        line.push_str(if value.as_bool() { "true" } else { "false" });
    } else if value.is_none() {
        line.push_str("null");
    } else {
        line.push_str("undefined");
    }
}

/// `Number(value)` of a [`is_console_primitive`] value (`%d`, `%i`, `%f`); `None` for any
/// other value, whose conversion may run code or throw.
fn console_number(value: Value) -> Option<f64> {
    if value.is_int() {
        Some(value.as_int() as f64)
    } else if value.is_float() {
        Some(value.as_f64())
    } else if value.is_bool() {
        Some(f64::from(u8::from(value.as_bool())))
    } else if value.is_none() {
        Some(0.0)
    } else if value.is_undefined() {
        Some(f64::NAN)
    } else {
        None
    }
}

/// Appends `String(Number.parseInt(String(number), 10))`: the integer prefix of the number's
/// text (`NaN` without one; a zero prefix is `0`, its sign dropped).
fn push_integer_prefix(line: &mut String, number: f64) {
    let mut storage = [0; 64];
    let text = super::ops_helpers::number_text(number, &mut storage);
    let (negative, rest) = text.strip_prefix('-').map_or((false, text), |rest| (true, rest));
    let digits = &rest[..rest.bytes().take_while(u8::is_ascii_digit).count()];
    if digits.is_empty() {
        line.push_str("NaN");
    } else if digits.bytes().all(|digit| digit == b'0') {
        line.push('0');
    } else {
        if negative {
            line.push('-');
        }
        line.push_str(digits);
    }
}

/// Appends `JSON.stringify(value) ?? ""` of a [`is_console_primitive`] value.
fn push_json(line: &mut String, value: Value) {
    if value.is_undefined() {
        return;
    }
    if value.is_float() && !value.as_f64().is_finite() {
        line.push_str("null");
    } else {
        push_to_string(line, value);
    }
}

/// Whether the console prints non-string values to `fd` without colors, deciding it once
/// per call ([`console_colors`]).
fn uncolored(rt: &mut Rt, fd: i64, colors: &mut Option<bool>) -> PyResult<bool> {
    if colors.is_none() {
        *colors = Some(console_colors(rt, fd)?);
    }
    Ok(*colors == Some(false))
}

/// Bun's `printf` substitution of the format string `format` from `args[start..]` (as
/// `internal:bun/inspect`'s `substitute` does it), appended to `line`: the index of the first
/// argument left, or `None` when a directive meets an argument only the formatter prints.
fn substitute(
    rt: &mut Rt,
    fd: i64,
    colors: &mut Option<bool>,
    line: &mut String,
    format: Gc<Str>,
    args: &[Value],
    start: usize,
) -> PyResult<Option<usize>> {
    let mut storage = String::new();
    let text: &str = if string::is_ascii(format)
        && let Some(units) = string::narrow_units(&format)
    {
        // SAFETY: the immutable string has the ASCII flag set.
        unsafe { core::str::from_utf8_unchecked(units) }
    } else {
        if push_text(&mut storage, format).is_none() {
            return Ok(None);
        }
        &storage
    };
    let mut next = start;
    let mut at = 0;
    while at < text.len() {
        let percent = if next < args.len() { text[at..].find('%').map(|offset| at + offset) } else { None };
        let Some(percent) = percent.filter(|&percent| percent != text.len() - 1) else {
            line.push_str(&text[at..]);
            break;
        };
        line.push_str(&text[at..percent]);
        let spec = text[percent + 1..].chars().next().expect("a character follows the '%'");
        match spec {
            's' | 'd' | 'i' | 'f' | 'o' | 'O' | 'j' => {
                let value = args[next];
                next += 1;
                if spec == 's' && let Some(text) = Gc::<Str>::exact(value) {
                    if push_text(line, text).is_none() {
                        return Ok(None);
                    }
                } else if !is_console_primitive(value) {
                    return Ok(None);
                } else {
                    match spec {
                        's' => push_to_string(line, value),
                        'd' | 'i' => push_integer_prefix(line, console_number(value).expect("a primitive")),
                        'f' => line.push_str(super::ops_helpers::number_text(
                            console_number(value).expect("a primitive"),
                            &mut [0; 64],
                        )),
                        'j' => push_json(line, value),
                        _ => {
                            if !uncolored(rt, fd, colors)? {
                                return Ok(None);
                            }
                            push_console_value(line, value);
                        }
                    }
                }
            }
            'c' => next += 1,
            '%' => line.push('%'),
            other => {
                line.push('%');
                line.push(other);
            }
        }
        at = percent + 1 + spec.len_utf8();
    }
    Ok(Some(next))
}

/// Whether `text` holds a `%`.
fn has_percent(text: Gc<Str>) -> bool {
    match string::narrow_units(&text) {
        Some(units) => units.contains(&b'%'),
        None => string::code_points(text).any(|point| point == u32::from(b'%')),
    }
}

/// The line `console.log(...args)` writes to `fd` (without its newline) when every argument
/// is a string, number, boolean, `null`, `undefined`, or plain uncolored object/array, as Bun's
/// formatter (`formatLog`) prints it. `None` when the TS formatter must print the line.
fn native_line(rt: &mut Rt, args: &[Value], fd: i64) -> PyResult<Option<String>> {
    let mut colors = None;
    let mut line = String::new();
    let mut index = 0;
    while index < args.len() {
        if index != 0 {
            line.push(' ');
        }
        let value = args[index];
        if let Some(text) = Gc::<Str>::exact(value) {
            if index + 1 < args.len() && has_percent(text) {
                match substitute(rt, fd, &mut colors, &mut line, text, args, index + 1)? {
                    Some(next) => index = next,
                    None => return Ok(None),
                }
            } else {
                if push_text(&mut line, text).is_none() {
                    return Ok(None);
                }
                index += 1;
            }
            continue;
        }
        if !uncolored(rt, fd, &mut colors)? {
            return Ok(None);
        }
        if is_console_primitive(value) {
            push_console_value(&mut line, value);
        } else if !super::node::util::format_bun_plain(rt, &mut line, value)? {
            return Ok(None);
        }
        index += 1;
    }
    Ok(Some(line))
}

/// The line `console.log(...args)` writes to `fd`, with its newline: [`native_line`], else
/// Bun's formatter (`formatLog`).
fn format_line(rt: &mut Rt, args: &[Value], fd: i64) -> PyResult<String> {
    if let Some(mut line) = native_line(rt, args, fd)? {
        line.push('\n');
        return Ok(line);
    }
    let colors = Value::from_bool(console_colors(rt, fd)?);
    let values = list::from_slice(rt, args)?;
    let mut line = console_formatter(rt, "formatLog", &[values, colors])?;
    line.push('\n');
    Ok(line)
}

fn console_print(rt: &mut Rt, args: &[Value], fd: i64) -> PyResult<Value> {
    if let [value] = args
        && let Some(text) = Gc::<Str>::exact(*value)
        && string::is_ascii(text)
        && let Some(bytes) = string::narrow_units(&text)
    {
        let mut line = String::with_capacity(bytes.len() + 1);
        // SAFETY: the bytes of an ASCII string are UTF-8.
        line.push_str(unsafe { core::str::from_utf8_unchecked(bytes) });
        line.push('\n');
        write_stream(rt, fd, &line)?;
    } else {
        let line = format_line(rt, args, fd)?;
        write_stream(rt, fd, &line)?;
    }
    Ok(Value::UNDEFINED)
}

fn console_log(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    console_print(rt, args, STDOUT)
}

fn console_error(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    console_print(rt, args, STDERR)
}

fn console_assert(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if js_truthy(arg(args, 0)) {
        return Ok(Value::UNDEFINED);
    }
    let mut line = String::from("Assertion failed");
    if args.len() > 1 {
        line.push_str(": ");
        let rest = format_line(rt, &args[1..], STDERR)?;
        line.push_str(&rest);
    } else {
        line.push('\n');
    }
    write_stream(rt, STDERR, &line)?;
    Ok(Value::UNDEFINED)
}

/// `console.dir(value, options)`: the value at `options.depth`.
fn console_dir(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let colors = Value::from_bool(console_colors(rt, STDOUT)?);
    let mut line = console_formatter(rt, "formatDir", &[arg(args, 0), arg(args, 1), colors])?;
    line.push('\n');
    write_stream(rt, STDOUT, &line)?;
    Ok(Value::UNDEFINED)
}

/// `console.table(data, properties)`.
fn console_table(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let colors = Value::from_bool(console_colors(rt, STDOUT)?);
    let text = console_formatter(rt, "consoleTable", &[arg(args, 0), arg(args, 1), colors])?;
    write_stream(rt, STDOUT, &text)?;
    Ok(Value::UNDEFINED)
}

/// A string quoted the way Node's inspector shows it.
fn quote(text: &str) -> String {
    let delimiter = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(delimiter);
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            c if c == delimiter => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(delimiter);
    out
}

/// Whether `key` prints unquoted as an object key.
fn is_identifier(key: &str) -> bool {
    let mut chars = key.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// Joins inspected entries as Node does: one line when short, else one entry per line.
fn braces(prefix: &str, open: &str, close: &str, entries: &[String], depth: usize) -> String {
    if entries.is_empty() {
        return format!("{prefix}{open}{close}");
    }
    let total: usize = entries.iter().map(|e| e.len() + 2).sum::<usize>() + prefix.len();
    if total <= 72 && !entries.iter().any(|e| e.contains('\n')) {
        return format!("{prefix}{open} {} {close}", entries.join(", "));
    }
    let indent = "  ".repeat(depth + 1);
    let closing = "  ".repeat(depth);
    let body: Vec<String> = entries.iter().map(|e| format!("{indent}{e}")).collect();
    format!("{prefix}{open}\n{}\n{closing}{close}", body.join(",\n"))
}

/// The name of a function or class, if any.
fn function_name(rt: &mut Rt, value: Value) -> PyResult<String> {
    let key = name(rt, "__name__")?;
    Ok(match attribute::getattr_opt(rt, value, key)? {
        Some(n) => Gc::<Str>::exact(n).map_or_else(String::new, rust_text),
        None => String::new(),
    })
}

/// Node-style `util.inspect` of `value` at nesting `depth`.
pub fn inspect(rt: &mut Rt, value: Value, depth: usize) -> PyResult<String> {
    if super::promise::is_promise(rt, value) {
        return super::promise::inspect_text(rt, value);
    }
    if let Some(text) = Gc::<Str>::exact(value) {
        return Ok(if depth == 0 { rust_text(text) } else { quote(&rust_text(text)) });
    }
    if let Some(n) = super::bigint::integer(value) {
        return Ok(format!("{}n", int::decimal_text(n)));
    }
    if is_primitive(value) || !value.is_heap() {
        if value.is_float() && value.as_f64() == 0.0 && value.as_f64().is_sign_negative() {
            return Ok("-0".into());
        }
        return to_text(rt, value);
    }
    if let Some(items) = Gc::<List>::downcast(value) {
        if depth > 2 {
            return Ok("[Array]".into());
        }
        let mut entries = Vec::with_capacity(list::len(items));
        let len = list::len(items);
        for index in 0..len.min(100) {
            let item = list::item_at(items, index).unwrap_or(Value::UNDEFINED);
            entries.push(inspect(rt, item, depth + 1)?);
        }
        if len > 100 {
            entries.push(format!("... {} more items", len - 100));
        }
        return Ok(braces("", "[", "]", &entries, depth));
    }
    if let Some(storage) = Gc::<Dict>::downcast(value) {
        let prefix = if properties::prototype(rt, storage).is_some_and(Value::is_none) {
            "[Object: null prototype] "
        } else {
            ""
        };
        if depth > 2 {
            return Ok("[Object]".into());
        }
        return inspect_properties(rt, value, prefix, depth);
    }
    if is_map(rt, value) || is_set(rt, value) {
        let map = is_map(rt, value);
        let length = collections::len(rt, value)?;
        let mut entries = Vec::with_capacity(length);
        let mut cursor = Cursor::default();
        while let Some((key, item)) = collections::next_entry(rt, value, &mut cursor)? {
            let shown = inspect(rt, key, depth + 1)?;
            entries.push(if map { format!("{shown} => {}", inspect(rt, item, depth + 1)?) } else { shown });
        }
        let prefix = format!("{}({length}) ", if map { "Map" } else { "Set" });
        return Ok(braces(&prefix, "{", "}", &entries, depth));
    }
    if is_regexp(rt, value) {
        return to_text(rt, value);
    }
    let base_exception = rt.ty(BuiltinType::BaseException);
    if mro::is_subtype(rt.type_of(value), base_exception) {
        let text = error_text(rt, value)?;
        return to_text(rt, text);
    }
    if let Some(ty) = Gc::<Type>::downcast(value) {
        let shown = ty.display_name().to_string();
        return Ok(format!("[class {shown}]"));
    }
    if is_callable(rt, value) {
        let shown = function_name(rt, value)?;
        return Ok(if shown.is_empty() || shown == "<lambda>" {
            "[Function (anonymous)]".into()
        } else {
            format!("[Function: {shown}]")
        });
    }
    let dunder = name(rt, "__dict__")?;
    if let Some(namespace) = attribute::getattr_opt(rt, value, dunder)?
        && Gc::<Dict>::downcast(namespace).is_some()
    {
        let class_name = rt.type_of(value).display_name().to_string();
        if depth > 2 {
            return Ok(format!("[{class_name}]"));
        }
        return inspect_properties(rt, namespace, &format!("{class_name} "), depth);
    }
    let shown = repr::repr(rt, value)?;
    Ok(Gc::<Str>::exact(shown).map_or_else(String::new, rust_text))
}

/// `{ key: value, … }` for a dict's own entries.
fn inspect_properties(rt: &mut Rt, value: Value, prefix: &str, depth: usize) -> PyResult<String> {
    let storage = Gc::<Dict>::downcast(value).expect("caller checked a dict");
    let mut entries = Vec::with_capacity(dict::len(storage));
    let mut cursor = 0;
    while let Some((key, item)) = dict::next_item(storage, &mut cursor) {
        let key_text = to_text(rt, key)?;
        let key_shown = if is_identifier(&key_text) { key_text } else { quote(&key_text) };
        let item_shown = inspect(rt, item, depth + 1)?;
        entries.push(format!("{key_shown}: {item_shown}"));
    }
    Ok(braces(prefix, "{", "}", &entries, depth))
}

// ---------------------------------------------------------------------------------------
// Math.
// ---------------------------------------------------------------------------------------

/// Pure typed entries (ADR 0184) of the `Math` functions on doubles: each computes what
/// [`unary`] (or `atan2`'s body) computes for number arguments, which is every argument
/// compiled code passes as `F64`.
macro_rules! math_sigs {
    (@double $x:ident) => { SigArg::F64 };
    ($($sig:ident = $func:ident($($x:ident),+);)+) => {
        mod math_c {
            // These libm functions accept every binary64 pattern; none takes
            // a pointer or relies on caller-owned storage.
            unsafe extern "C" {
                $(pub(super) safe fn $func($($x: f64),+) -> f64;)+
            }
        }
        $(static $sig: NativeSig = NativeSig {
            entry: math_c::$func as *const (),
            thread: false,
            args: &[$(math_sigs!(@double $x)),+],
            ret: SigRet::F64,
            effects: SigEffects::PURE,
        };)+
    };
}

math_sigs! {
    CBRT = cbrt(x);
    TAN = tan(x);
    ASIN = asin(x);
    ACOS = acos(x);
    ATAN = atan(x);
    ATAN2 = atan2(y, x);
    SINH = sinh(x);
    COSH = cosh(x);
    TANH = tanh(x);
    EXP = exp(x);
    EXPM1 = expm1(x);
    LOG = log(x);
    LOG2 = log2(x);
    LOG10 = log10(x);
    LOG1P = log1p(x);
}

pub(super) static MATH_FUNCTIONS: &[MethodDef] = &[
    function("abs", math_abs).with_js_length(1),
    function("floor", math_floor).with_js_length(1),
    function("ceil", math_ceil).with_js_length(1),
    function("round", math_round).with_js_length(1),
    function("trunc", math_trunc).with_js_length(1),
    function("sign", math_sign).with_js_length(1),
    function("sqrt", math_sqrt).with_js_length(1),
    function("cbrt", math_cbrt).with_sig(&CBRT).with_js_length(1),
    function("pow", math_pow).with_js_length(2),
    function("min", math_min).with_js_length(2),
    function("max", math_max).with_js_length(2),
    function("sin", math_sin).with_js_length(1),
    function("cos", math_cos).with_js_length(1),
    function("tan", math_tan).with_sig(&TAN).with_js_length(1),
    function("asin", math_asin).with_sig(&ASIN).with_js_length(1),
    function("acos", math_acos).with_sig(&ACOS).with_js_length(1),
    function("atan", math_atan).with_sig(&ATAN).with_js_length(1),
    function("atan2", math_atan2).with_sig(&ATAN2).with_js_length(2),
    function("sinh", math_sinh).with_sig(&SINH).with_js_length(1),
    function("cosh", math_cosh).with_sig(&COSH).with_js_length(1),
    function("tanh", math_tanh).with_sig(&TANH).with_js_length(1),
    function("exp", math_exp).with_sig(&EXP).with_js_length(1),
    function("expm1", math_expm1).with_sig(&EXPM1).with_js_length(1),
    function("log", math_log).with_sig(&LOG).with_js_length(1),
    function("log2", math_log2).with_sig(&LOG2).with_js_length(1),
    function("log10", math_log10).with_sig(&LOG10).with_js_length(1),
    function("log1p", math_log1p).with_sig(&LOG1P).with_js_length(1),
    function("clz32", math_clz32).with_js_length(1),
    imul::JS,
    fround::JS,
    math_hypot::JS.with_js_length(2),
    function("sumPrecise", super::math_number::math_sum_precise).with_js_length(1),
    function("random", math_random),
];

/// The first argument as a double.
fn num_arg(rt: &mut Rt, args: &[Value], index: usize) -> PyResult<f64> {
    js_to_number(rt, arg(args, index))
}

/// A one-argument `Math` function on doubles.
fn unary(rt: &mut Rt, args: &[Value], f: fn(f64) -> f64) -> PyResult<Value> {
    Ok(Value::from_f64(f(num_arg(rt, args, 0)?)))
}

/// A rounding function: ints pass through, integral results become ints.
fn rounding(rt: &mut Rt, args: &[Value], f: fn(f64) -> f64) -> PyResult<Value> {
    let value = arg(args, 0);
    if value.is_int() {
        return Ok(value);
    }
    Ok(number_value(f(num_arg(rt, args, 0)?)))
}

pub(super) fn math_abs(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    if value.is_int() {
        return Ok(int_value(value.as_int().abs()));
    }
    unary(rt, args, f64::abs)
}
pub(super) fn math_floor(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    rounding(rt, args, f64::floor)
}
/// Implements `Math.ceil` for both ordinary dispatch and the tracing leaf.
pub(super) fn math_ceil(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    rounding(rt, args, f64::ceil)
}
pub(super) fn math_round(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    rounding(rt, args, js_round)
}
/// `Math.round` of a double: half-way cases round up, and a negative result of zero is `-0`.
#[inline]
pub(super) fn js_round(x: f64) -> f64 {
    if !x.is_finite() || x.fract() == 0.0 {
        return x;
    }
    // `floor(x + 0.5)` would round up the largest double below 0.5 (the sum rounds to 1);
    // the fraction `x - floor(x)` is exact.
    let floor = x.floor();
    let rounded = if x - floor >= 0.5 { floor + 1.0 } else { floor };
    if rounded == 0.0 && x < 0.0 { -0.0 } else { rounded }
}
pub(super) fn math_trunc(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    rounding(rt, args, f64::trunc)
}
fn math_sign(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = arg(args, 0);
    if x.is_int() {
        return Ok(int_value(x.as_int().signum()));
    }
    Ok(sign_number(js_to_number(rt, x)?))
}

/// The sign of a Number, preserving NaN and signed zero.
#[inline]
pub(super) fn sign_number(x: f64) -> Value {
    if x.is_nan() || x == 0.0 { Value::from_f64(x) } else { int_value(if x > 0.0 { 1 } else { -1 }) }
}
pub(super) fn math_sqrt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, f64::sqrt)
}
fn math_cbrt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::cbrt(x))
}
fn math_pow(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = num_arg(rt, args, 0)?;
    let y = num_arg(rt, args, 1)?;
    Ok(number_value(super::js_pow(x, y)))
}

/// `Math.min`/`Math.max`.
fn extreme(rt: &mut Rt, args: &[Value], max: bool) -> PyResult<Value> {
    if !args.is_empty() && args.iter().all(|v| v.is_int()) {
        let ints = args.iter().map(|v| v.as_int());
        let pick = if max { ints.max() } else { ints.min() };
        return Ok(int_value(pick.unwrap_or(0)));
    }
    let mut best = if max { f64::NEG_INFINITY } else { f64::INFINITY };
    for &value in args {
        let x = js_to_number(rt, value)?;
        best = extreme_step(best, x, max);
    }
    Ok(Value::from_f64(best))
}
/// One double reduction step, including NaN propagation and the signed-zero tie break.
#[inline]
pub(super) fn extreme_step(best: f64, x: f64, max: bool) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if best.is_nan() {
        return best;
    }
    let better = if max {
        x > best || (x == 0.0 && best == 0.0 && best.is_sign_negative())
    } else {
        x < best || (x == 0.0 && best == 0.0 && x.is_sign_negative())
    };
    if better { x } else { best }
}

pub(super) fn math_min(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    extreme(rt, args, false)
}
pub(super) fn math_max(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    extreme(rt, args, true)
}
pub(super) fn math_sin(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, f64::sin)
}
pub(super) fn math_cos(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, f64::cos)
}
fn math_tan(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::tan(x))
}
fn math_asin(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::asin(x))
}
fn math_acos(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::acos(x))
}
fn math_atan(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::atan(x))
}
fn math_atan2(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let y = num_arg(rt, args, 0)?;
    let x = num_arg(rt, args, 1)?;
    Ok(Value::from_f64(math_c::atan2(y, x)))
}
fn math_sinh(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::sinh(x))
}
fn math_cosh(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::cosh(x))
}
fn math_tanh(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::tanh(x))
}
fn math_exp(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::exp(x))
}
fn math_expm1(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::expm1(x))
}
fn math_log(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::log(x))
}
fn math_log2(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::log2(x))
}
fn math_log10(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::log10(x))
}
fn math_log1p(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unary(rt, args, |x| math_c::log1p(x))
}
pub(super) fn math_clz32(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = js_to_uint32(rt, arg(args, 0))?;
    Ok(int_value(i64::from(x.leading_zeros())))
}
#[crate::binding::native(js, pure)]
pub(super) fn imul(a: i32, b: i32) -> i32 {
    a.wrapping_mul(b)
}
#[crate::binding::native(js, pure)]
pub(super) fn fround(x: f64) -> f64 {
    f64::from(x as f32)
}
#[crate::binding::native(js = "hypot")]
fn math_hypot(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let norm = match args {
        [] => 0.0,
        &[a] => js_to_number(rt, a)?.abs(),
        &[a, b] => hypot2(js_to_number(rt, a)?, js_to_number(rt, b)?),
        &[a, b, c] => hypot3(js_to_number(rt, a)?, js_to_number(rt, b)?, js_to_number(rt, c)?),
        _ => hypot_scaled(args.iter().map(|&value| js_to_number(rt, value)))?,
    };
    Ok(Value::from_f64(norm))
}

/// The two-number norm, where either infinity wins over a NaN.
#[inline]
pub fn hypot2(x: f64, y: f64) -> f64 {
    if x.is_infinite() || y.is_infinite() { f64::INFINITY } else { x.hypot(y) }
}

/// The three-number norm without overflow or underflow in the individual squares.
#[inline]
pub fn hypot3(x: f64, y: f64, z: f64) -> f64 {
    let high = x.abs().max(y.abs()).max(z.abs());
    if high.is_infinite() {
        return high;
    }
    // Power-of-two scaling avoids rounding during normalization, even in the subnormal range.
    const LIMIT: f64 = f64::from_bits((1023 + 511) << 52);
    const UP: f64 = f64::from_bits((1023 + 564) << 52);
    const DOWN: f64 = f64::from_bits((1023 - 564) << 52);
    let scale = if high > LIMIT { DOWN } else if high < 1.0 / LIMIT { UP } else { 1.0 };
    let (a, b, c) = (x * scale, y * scale, z * scale);
    (a * a + b * b + c * c).sqrt() / scale
}

#[inline]
fn hypot_scaled<E>(values: impl IntoIterator<Item = Result<f64, E>>) -> Result<f64, E> {
    let mut max = 0.0_f64;
    let mut sum = 0.0;
    for value in values {
        let abs = value?.abs();
        sum = hypot_step(max, sum, abs);
        max = max.max(abs);
    }
    Ok(if max.is_infinite() { max } else { sum.sqrt() * max })
}

/// Adds an absolute value to the scaled sum. A NaN remains sticky until the final infinity check.
#[inline]
pub fn hypot_step(max: f64, sum: f64, abs: f64) -> f64 {
    if abs.is_nan() {
        return f64::NAN;
    }
    if abs.is_infinite() {
        return sum;
    }
    if max < abs {
        let scale = max / abs;
        return sum.mul_add(scale * scale, 1.0);
    }
    if max != 0.0 {
        let scale = abs / max;
        return scale.mul_add(scale, sum);
    }
    sum
}

/// Shift counts for xorshift128+: low left, low right, then high right.
pub const RANDOM_SHIFTS: [u32; 3] = [23, 17, 26];
/// Number of random bits converted exactly into the binary64 significand.
pub const RANDOM_BITS: u32 = 53;

/// The next high word of JSC's xorshift128+ recurrence.
#[inline]
const fn next_random_word(mut low: u64, high: u64) -> u64 {
    let [left, right, other] = RANDOM_SHIFTS;
    low ^= low << left;
    low ^= low >> right;
    low ^ (high ^ (high >> other))
}

/// Restarts this realm's `Math.random` from `seed`: the same seed gives the same sequence.
#[inline]
pub(super) fn set_random_seed(rt: &mut Rt, seed: u32) {
    let realm = rt.shared_mut();
    realm.js_random_seed = seed;
    // JSC initializes both words from the seed (nonzero) and advances once.
    let word = u64::from(seed.max(1));
    realm.js_random_state = [word, next_random_word(word, word)];
}

fn math_random(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let realm = rt.shared_mut();
    let [low, high] = realm.js_random_state;
    let next = next_random_word(low, high);
    realm.js_random_state = [high, next];
    let bits = high.wrapping_add(next) & ((1_u64 << RANDOM_BITS) - 1);
    Ok(Value::from_f64(bits as f64 / (1_u64 << RANDOM_BITS) as f64))
}



// ---------------------------------------------------------------------------------------
// Object.
// ---------------------------------------------------------------------------------------

// Proxies, key coercion and Python interop can all run user code. These entries serve
// the cases the recorder cannot answer with plain storage guards.
macro_rules! property_entry {
    (@arg $arg:ident) => { SigArg::Value };
    ($sig:ident, $entry:ident, $body:path, $($arg:ident),+) => {
        pub(super) static $sig: NativeSig = NativeSig {
            entry: $entry as *const (),
            thread: true,
            args: &[$(property_entry!(@arg $arg)),+],
            ret: SigRet::Value,
            effects: SigEffects::CALLBACKS.union(SigEffects::THROWS),
        };
        extern "C" fn $entry(th: *mut abi::Thread, $($arg: Value),+) -> Value {
            // SAFETY: the caller published its frame and exclusively lent the VM thread.
            let vm = unsafe { VmThread::from_thread(th) };
            $body(&mut vm.rt, Value::NONE, &[$($arg),+]).unwrap_or(Value::ERR)
        }
    };
}

property_entry!(KEYS_SIG, keys_entry, object_keys, obj);
property_entry!(SYMBOLS_SIG, symbols_entry, object_symbols, obj);
property_entry!(DESCRIPTOR_SIG, descriptor_entry, object_descriptor, obj, key);
property_entry!(HAS_OWN_SIG, has_own_entry, object_has_own, obj, key);
property_entry!(HAS_OWN_PROPERTY_SIG, has_own_property_entry, super::protos::object_has_own_property, obj, key);
property_entry!(OWN_KEYS_SIG, own_keys_entry, proxy::reflect_own_keys, obj);

pub(super) static OBJECT_STATICS: &[MethodDef] = &[
    constructor(object_new),
    MethodDef::method("__init__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: ignore_init }),
    static_fn("keys", object_keys).as_intrinsic(Intrinsic::JsObjectKeys).with_sig(&KEYS_SIG),
    static_fn("getOwnPropertyNames", object_names),
    static_fn("getOwnPropertyDescriptor", object_descriptor).as_intrinsic(Intrinsic::JsOwnDescriptor).with_sig(&DESCRIPTOR_SIG),
    static_fn("getOwnPropertySymbols", object_symbols).as_intrinsic(Intrinsic::JsOwnSymbols).with_sig(&SYMBOLS_SIG),
    static_fn("values", object_values),
    static_fn("entries", object_entries),
    static_fn("assign", object_assign),
    static_fn("create", object_create),
    static_fn("fromEntries", object_from_entries),
    static_fn("hasOwn", object_has_own).as_intrinsic(Intrinsic::JsHasOwn).with_sig(&HAS_OWN_SIG),
    static_fn("is", object_is).with_js_length(2),
    static_fn("freeze", object_freeze),
    static_fn("seal", object_seal),
    static_fn("preventExtensions", object_prevent_extensions),
    static_fn("isExtensible", object_is_extensible),
    static_fn("isFrozen", object_is_frozen),
    static_fn("isSealed", object_is_sealed),
    static_fn("getPrototypeOf", object_get_prototype_of),
    static_fn("setPrototypeOf", object_set_prototype_of),
    static_fn("defineProperty", object_define_property)
        .with_trace(trace_define_property)
        .with_probe(probe_define_property),
    static_fn("defineProperties", object_define_properties),
    static_fn("getOwnPropertyDescriptors", object_descriptors),
    static_fn("groupBy", object_group_by),
];

fn object_new(rt: &mut Rt, cls: Value, args: &[Value]) -> PyResult<Value> {
    // `class X extends Object`: an ordinary instance of the subclass.
    if let Some(class) = Gc::<Type>::downcast(cls)
        && !is_object_ctor(rt, cls)
    {
        return objects::instance::new(rt, class);
    }
    let value = arg(args, 0);
    if value.is_none() || value.is_undefined() {
        return dict::new(rt);
    }
    to_object(rt, value)
}

/// Boxes a primitive with the corresponding internal slot and intrinsic prototype.
fn wrap_primitive(rt: &mut Rt, mut value: Value) -> PyResult<Option<Value>> {
    let key = if value.is_str() {
        &JS_STRING_CTOR
    } else if value.is_bool() {
        &JS_BOOLEAN_CTOR
    } else if value.is_int() || value.is_float() {
        &JS_NUMBER_CTOR
    } else if super::bigint::integer(value).is_some() {
        &JS_BIGINT_WRAPPER
    } else if super::symbols::is_symbol_value(value) {
        &JS_SYMBOL_WRAPPER
    } else if value.is_bigint() {
        value = number_value(js_to_number(rt, value)?);
        &JS_NUMBER_CTOR
    } else {
        return Ok(None);
    };
    let class = registered(rt, key)?;
    wrapper(rt, class, value).map(Some)
}

/// `ToObject`: reject nullish values, box primitives, and keep objects unchanged.
#[inline]
pub fn to_object(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let value = require_object(rt, value)?;
    Ok(wrap_primitive(rt, value)?.unwrap_or(value))
}

/// The nullish check for operations that can query primitive properties without boxing.
fn require_object(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if value.is_none() || value.is_undefined() {
        return Err(type_error(rt, "Cannot convert undefined or null to object"));
    }
    Ok(value)
}

fn object_symbols(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if properties::own_string_storage(rt, arg(args, 0)).is_some() {
        return list::from_slice(rt, &[]);
    }
    let obj = require_object(rt, arg(args, 0))?;
    if proxy::is_proxy(rt, obj) || generic_object(rt, obj) {
        return proxy::symbol_keys(rt, obj);
    }
    let out = list::with_capacity(rt, 0)?;
    if let Some(items) = super::js_array(rt, obj) {
        super::array_props::append_own_symbols(rt, items, out)?;
        return Ok(out.value(rt));
    }
    super::symbols::append_own_symbols(rt, obj, out)?;
    Ok(out.value(rt))
}

pub(super) fn object_keys(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let obj = require_object(rt, arg(args, 0))?;
    Ok(own_keys(rt, obj)?.value(rt))
}

fn object_names(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let obj = require_object(rt, arg(args, 0))?;
    Ok(string_keys(rt, obj, false)?.value(rt))
}

fn object_descriptor(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let obj = require_object(rt, arg(args, 0))?;
    let key = properties::key(rt, arg(args, 1))?;
    if key.is_str() && let Some(map) = super::exact_property_dict(rt, obj)
        && let Some(Some(value)) = dict::lookup_fast(rt, map, key)
    {
        return properties::Property::data(value, true, true, true).reflect(rt);
    }
    let descriptor = super::lazy_globals::reflect_own(rt, obj, key)?;
    descriptor.map_or(Ok(Value::UNDEFINED), |desc| desc.reflect(rt))
}

/// `Object.groupBy(items, callback)`: self-hosted; runs the callback, so no `NativeSig`.
fn object_group_by(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    super::selfhosted::call(rt, "groupBy", &[arg(args, 0), arg(args, 1)])
}

fn object_values(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let obj = require_object(rt, arg(args, 0))?;
    let keys = own_keys(rt, obj)?;
    let out = list::with_capacity(rt, list::len(keys))?;
    for index in 0..list::len(keys) {
        let key = list::item_at(keys, index).unwrap_or(Value::UNDEFINED);
        let value = get_prop(rt, obj, key)?;
        list::append(rt, out, value)?;
    }
    Ok(out.value(rt))
}

fn object_entries(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let obj = require_object(rt, arg(args, 0))?;
    let keys = own_keys(rt, obj)?;
    let out = list::with_capacity(rt, list::len(keys))?;
    for index in 0..list::len(keys) {
        let key = list::item_at(keys, index).unwrap_or(Value::UNDEFINED);
        let value = get_prop(rt, obj, key)?;
        let pair = list::from_slice(rt, &[key, value])?;
        list::append(rt, out, pair)?;
    }
    Ok(out.value(rt))
}

fn object_assign(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let target = to_object(rt, value)?;
    super::ops_helpers::with_converted(rt, value, target, |rt, target| {
        for &source in args.iter().skip(1) {
            if super::object_literal::assign_literal(rt, target, source)? { continue; }
            super::copy_enumerable(rt, source, |rt, key, property| {
                let value = property.read(rt, source)?;
                set_prop(rt, target, key, value)
            })?;
        }
        Ok(target)
    })
}

pub(super) fn object_create(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let proto = arg(args, 0);
    let created = properties::create(rt, proto)?;
    let properties = arg(args, 1);
    if !properties.is_undefined() {
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, created);
            define_properties(rt, created, properties)
        })?;
    }
    Ok(created)
}

/// `ObjectDefineProperties`: every own enumerable key of `properties` (symbols included)
/// read as a descriptor first, then defined in order.
fn define_properties(rt: &mut Rt, target: Value, properties: Value) -> PyResult<()> {
    let properties = require_object(rt, properties)?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, properties);
        let keys = proxy::own_keys(rt, properties)?;
        roots.set(1, keys.value(rt));
        let pairs = list::with_capacity(rt, list::len(keys) * 2)?;
        roots.set(2, pairs.value(rt));
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).expect("own key");
            if properties::reflect_own(rt, properties, key)?.is_some_and(properties::Property::enumerable) {
                let descriptor = get_prop(rt, properties, key)?;
                list::append(rt, pairs, key)?;
                list::append(rt, pairs, descriptor)?;
            }
        }
        for index in (0..list::len(pairs)).step_by(2) {
            let key = list::item_at(pairs, index).expect("key");
            let descriptor = list::item_at(pairs, index + 1).expect("descriptor");
            define(rt, target, key, descriptor)?;
        }
        Ok(())
    })
}

fn object_define_properties(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let obj = arg(args, 0);
    if !super::is_js_object(obj) {
        return Err(type_error(rt, "Object.defineProperties applied to a non-object"));
    }
    define_properties(rt, obj, arg(args, 1))?;
    Ok(obj)
}

fn object_descriptors(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let obj = require_object(rt, arg(args, 0))?;
    let out = dict::new(rt)?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, out);
        let target = Gc::<Dict>::exact(out).expect("fresh dict");
        let keys = proxy::own_keys(rt, obj)?;
        roots.set(1, keys.value(rt));
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).expect("own key");
            if let Some(property) = properties::reflect_own(rt, obj, key)? {
                let descriptor = property.reflect(rt)?;
                roots.set(2, descriptor);
                properties::define_data(rt, target, key, descriptor)?;
            }
        }
        Ok(out)
    })
}

fn object_from_entries(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    abi::rooted(rt, 3, |rt, roots| {
        let out = dict::new(rt)?;
        roots.set(0, out);
        let target = Gc::<Dict>::exact(out).expect("fresh dict");
        let iterable = arg(args, 0);
        let method = super::control::iterator_property(rt, iterable)?;
        super::control::for_each_value(rt, iterable, method, |rt, entry| {
            if !super::is_js_object(entry) {
                return Err(type_error(rt, "Iterator value is not an entry object"));
            }
            let key = super::ops_helpers::get_elem(rt, entry, int_value(0))?;
            roots.set(1, key);
            let value = super::ops_helpers::get_elem(rt, entry, int_value(1))?;
            roots.set(2, value);
            let key = properties::key(rt, key)?;
            properties::define_data(rt, target, key, value)
        })?;
        Ok(out)
    })
}

fn object_has_own(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let obj = require_object(rt, arg(args, 0))?;
    Ok(Value::from_bool(has_own(rt, obj, arg(args, 1))?))
}

fn object_is(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(properties::same_value(arg(args, 0), arg(args, 1))))
}

fn object_freeze(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    set_integrity(rt, arg(args, 0), true)
}

fn object_seal(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    set_integrity(rt, arg(args, 0), false)
}

fn set_integrity(rt: &mut Rt, value: Value, freeze: bool) -> PyResult<Value> {
    if proxy::is_proxy(rt, value) || generic_object(rt, value) {
        if !proxy::set_integrity_level(rt, value, freeze)? {
            return Err(type_error(rt, "Cannot freeze or seal the proxy"));
        }
        return Ok(value);
    }
    if let Some(items) = super::js_array(rt, value) {
        super::array_props::integrity(rt, items, freeze)?;
    } else if let Some(result) = super::typed_array::integrity(rt, value, freeze)? {
        if !result {
            return Err(type_error(rt, "Cannot change integrity of this array buffer view"));
        }
    } else if let Some(storage) = Gc::<Dict>::downcast(value) {
        properties::seal(rt, storage, freeze)?;
    } else if let Some(storage) = super::native_props::materialize(rt, value)? {
        properties::seal(rt, storage, freeze)?;
    }
    Ok(value)
}

/// Whether `value`'s integrity operations are its internal methods' generic composition
/// (the class views).
fn generic_object(rt: &Rt, value: Value) -> bool {
    super::native_expando::accepts(rt, value)
        || super::class_prototype::ordinary_instance(rt, value)
        || super::class_prototype::uses_class_prototype_protocol(rt, value)
        || super::function_props::js_function(value).is_some()
}

fn object_prevent_extensions(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    if proxy::is_proxy(rt, value) || generic_object(rt, value) {
        if !proxy::prevent_extensions(rt, value)? {
            return Err(type_error(rt, "'preventExtensions' on proxy: trap returned falsish"));
        }
        return Ok(value);
    }
    if let Some(items) = super::js_array(rt, value) {
        super::array_props::prevent_extensions(rt, items)?;
    } else if let Some(result) = super::typed_array::prevent_extensions(rt, value)? {
        if !result {
            return Err(type_error(rt, "Cannot prevent extensions of this array buffer view"));
        }
    } else if let Some(storage) = Gc::<Dict>::downcast(value) {
        properties::prevent_extensions(rt, storage)?;
    } else if let Some(storage) = super::native_props::materialize(rt, value)? {
        properties::prevent_extensions(rt, storage)?;
    }
    Ok(value)
}

fn object_is_extensible(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    if proxy::is_proxy(rt, value) || generic_object(rt, value) {
        return Ok(Value::from_bool(proxy::is_extensible(rt, value)?));
    }
    let result = if let Some(items) = super::js_array(rt, value) {
        super::array_props::is_extensible(rt, items)
    } else if let Some(result) = super::typed_array::is_extensible(rt, value) {
        result
    } else if let Some(storage) = Gc::<Dict>::downcast(value).or_else(|| super::native_props::storage(rt, value)) {
        properties::extensible(rt, storage)
    } else {
        super::is_js_object(value)
    };
    Ok(Value::from_bool(result))
}

fn object_is_frozen(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    object_integrity(rt, arg(args, 0), true)
}

fn object_is_sealed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    object_integrity(rt, arg(args, 0), false)
}

fn object_integrity(rt: &mut Rt, value: Value, frozen: bool) -> PyResult<Value> {
    if proxy::is_proxy(rt, value) || generic_object(rt, value) {
        return Ok(Value::from_bool(proxy::test_integrity_level(rt, value, frozen)?));
    }
    let result = if let Some(items) = super::js_array(rt, value) {
        super::array_props::test_integrity(rt, items, frozen)?
    } else if let Some(result) = super::typed_array::test_integrity(rt, value, frozen)? {
        result
    } else if let Some(storage) = Gc::<Dict>::downcast(value) {
        properties::sealed(rt, storage, frozen)?
    } else if let Some(storage) = super::native_props::materialize(rt, value)? {
        properties::sealed(rt, storage, frozen)?
    } else {
        !super::is_js_object(value)
    };
    Ok(Value::from_bool(result))
}

pub(super) fn object_get_prototype_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let obj = require_object(rt, arg(args, 0))?;
    proxy::get_prototype_of(rt, obj)
}

fn object_set_prototype_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (obj, proto) = (arg(args, 0), arg(args, 1));
    let obj = require_object(rt, obj)?;
    if !proto.is_none() && !super::is_js_object(proto) {
        return Err(type_error(rt, "Object prototype may only be an Object or null"));
    }
    if proxy::is_proxy(rt, obj) {
        if !proxy::set_prototype_of(rt, obj, proto)? {
            return Err(type_error(rt, "'setPrototypeOf' on proxy: trap returned falsish"));
        }
        return Ok(obj);
    }
    if let Err(message) = properties::object_set_prototype(rt, obj, proto)? {
        return Err(properties::set_prototype_error(rt, obj, message));
    }
    Ok(obj)
}

/// Defines a property without running an existing setter.
fn define(rt: &mut Rt, obj: Value, key: Value, descriptor: Value) -> PyResult<()> {
    let key = properties::key(rt, key)?;
    // A host global not loaded yet is an existing property (as Bun's are): the definition
    // validates against and changes it.
    if super::lazy_globals::pending(rt, obj, key) {
        super::lazy_globals::resolve(rt, obj, key)?;
    }
    if !proxy::define_own_property(rt, obj, key, descriptor)? {
        return Err(type_error(rt, "Cannot define property"));
    }
    Ok(())
}

fn object_define_property(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(defined) = properties::define_quietly(rt, arg(args, 0), arg(args, 1), arg(args, 2)) {
        return defined.map(|()| arg(args, 0));
    }
    let obj = require_object(rt, arg(args, 0))?;
    define(rt, obj, arg(args, 1), arg(args, 2))?;
    Ok(obj)
}

/// Whether `Object.defineProperty(obj, key, desc)` is the form that runs no guest code
/// ([`properties::define_quietly`]): a new key of a plain object from a descriptor literal,
/// with no allocation observer armed. The define allocates (the descriptor table, the
/// object's own table), and an observer reads the running frame at each allocation, which
/// compiled code has not published.
fn probe_define_property(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> bool {
    names.is_none()
        && !rt.heap().alloc_observed()
        && properties::defines_quietly(rt, arg(args, 0), arg(args, 1), arg(args, 2))
}

fn trace_define_property(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    // An observer armed after the trace was recorded sends the call back to the interpreter.
    if !names.is_none() || rt.heap().alloc_observed() {
        return None;
    }
    properties::define_quietly(rt, arg(args, 0), arg(args, 1), arg(args, 2))
        .map(|defined| defined.map(|()| arg(args, 0)))
}

// ---------------------------------------------------------------------------------------
// Array, String, Number, Boolean.
// ---------------------------------------------------------------------------------------

pub(super) static ARRAY_STATICS: &[MethodDef] = &[
    constructor(array_new),
    MethodDef::method("__init__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: array_init }),
    static_fn("isArray", array_is_array).as_intrinsic(Intrinsic::IsArray),
    MethodDef::class_method("from", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: array_from }).with_js_receiver(),
    MethodDef::class_method("of", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: array_of }).with_js_receiver(),
    static_fn("fromAsync", array_from_async),
];

/// `Array.fromAsync(items, mapfn?, thisArg?)`: self-hosted (an async function); runs JS, so
/// no `NativeSig`.
fn array_from_async(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let array = registered(rt, &JS_ARRAY_CTOR)?.value(rt);
    super::selfhosted::call(rt, "fromAsync", &[array, arg(args, 0), arg(args, 1), arg(args, 2)])
}

/// Whether `value` is an instance of a JS class extending `Array` (a `list` of that class).
pub(super) fn is_array_subclass_instance(rt: &Rt, value: Value) -> bool {
    value.is_obj() && type_rt(rt, &JS_ARRAY_CTOR).is_some_and(|ty| mro::is_subtype(rt.type_of(value), ty))
}

/// `super(...args)` of a class extending `Array`: fills the instance as `Array(...args)`.
fn array_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(items) = Gc::<List>::downcast(this).filter(|_| is_array_subclass_instance(rt, this)) else {
        return Ok(Value::NONE);
    };
    if args.len() == 1 && (args[0].is_int() || args[0].is_float()) {
        let n = number_of(args[0]).unwrap_or(f64::NAN);
        if !(n >= 0.0 && n.fract() == 0.0 && n < 4_294_967_296.0) {
            return Err(range_error(rt, "Array length must be a positive integer of safe magnitude."));
        }
        list::resize_js(rt, items, n as usize)?;
    } else {
        list::extend_from_slice(rt, items, args)?;
    }
    Ok(Value::NONE)
}

fn array_new(rt: &mut Rt, cls: Value, args: &[Value]) -> PyResult<Value> {
    // `class X extends Array`: an empty list of the subclass; `super(...)` fills it.
    if let Some(class) = Gc::<Type>::downcast(cls)
        && !is_array_ctor(rt, cls)
    {
        let items = list::new_empty(rt, class)?;
        return Ok(items.value(rt));
    }
    if args.len() == 1 && (args[0].is_int() || args[0].is_float()) {
        let n = number_of(args[0]).unwrap_or(f64::NAN);
        if !(n >= 0.0 && n.fract() == 0.0 && n < 4_294_967_296.0) {
            return Err(range_error(rt, "Array length must be a positive integer of safe magnitude."));
        }
        let n = n as usize;
        let out = list::with_capacity(rt, n)?;
        list::resize_js(rt, out, n)?;
        return Ok(out.value(rt));
    }
    list::from_slice(rt, args)
}

fn array_is_array(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    if proxy::is_proxy(rt, value) {
        return Ok(Value::from_bool(proxy::is_array(rt, value)?));
    }
    Ok(Value::from_bool(super::arguments::is_array(rt, value)))
}

/// The result of `Array.from`/`Array.of` called on `cls`: `items` itself for `Array`, else a
/// `new cls()` (a class extending `Array`, its constructor run) holding the items.
fn constructed_from(rt: &mut Rt, cls: Value, items: Value) -> PyResult<Value> {
    let subclass = Gc::<Type>::downcast(cls).is_some_and(|class| {
        !is_array_ctor(rt, cls) && type_rt(rt, &JS_ARRAY_CTOR).is_some_and(|array| mro::is_subtype(class, array))
    });
    if !subclass {
        return Ok(items);
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, items);
        let target = super::construct(rt, cls, &[])?;
        roots.set(1, target);
        if let Some(target) = Gc::<List>::downcast(target) {
            list::extend(rt, target, roots[0])?;
        }
        Ok(roots[1])
    })
}

fn array_from(rt: &mut Rt, cls: Value, args: &[Value]) -> PyResult<Value> {
    let items = array_from_items(rt, args)?;
    constructed_from(rt, cls, items)
}

fn array_from_items(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let source = arg(args, 0);
    let map = arg(args, 1);
    if !map.is_undefined() && !is_callable(rt, map) {
        return Err(type_error(rt, "Array.from mapper is not callable"));
    }
    if source.is_none() || source.is_undefined() {
        return Err(type_error(rt, "Array.from requires an array-like or iterable object"));
    }
    let callback = if map.is_undefined() { None } else { Some(Callback::new(rt, map, arg(args, 2))?) };
    if let Some(pure) = callback.as_ref().and_then(|callback| callback.pure(rt))
        && let Some(items) = pure_from(rt, source, pure)?
    {
        return Ok(items);
    }
    let method = super::control::iterator_property(rt, source)?;
    // Objects supplied by Python may be iterable through their slots.
    let native = method.is_none() && super::control::python_iteration_fallback(rt, source);
    if !method.is_some_and(|value| !value.is_none() && !value.is_undefined()) && !native {
        return array_like_items(rt, source, callback.as_ref());
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(1, method.unwrap_or(Value::UNDEFINED));
        let out = list::with_capacity(rt, Gc::<List>::downcast(source).map_or(0, list::len))?;
        roots.set(0, out.value(rt));
        super::control::for_each_value(rt, source, method, |rt, item| {
            let item = match &callback {
                None => item,
                Some(callback) => callback.call(rt, &[item, int_value(list::len(out) as i64)])?,
            };
            list::append(rt, out, item)
        })?;
        Ok(roots[0])
    })
}

/// `Array.from`'s items of the array-like `source`. A plain object without elements
/// ([`IndexFree`](super::ops_helpers::IndexFree)) reads as `undefined` at every index without
/// a lookup: all at once without a callback or with a [`Pure`] one ([`filled_items`]), else
/// each until a call gives it an element.
fn array_like_items(rt: &mut Rt, source: Value, callback: Option<&Callback>) -> PyResult<Value> {
    let key = name(rt, "length")?;
    let length = get_prop(rt, source, key)?;
    let n = js_to_number(rt, length)?.clamp(0.0, 4_294_967_295.0) as usize;
    // Only now: the `length` getter or `valueOf` may have given `source` an element.
    let empty = if n > 1 { super::ops_helpers::IndexFree::of(rt, source) } else { None };
    // No callback leaves each item, as `x => x` would.
    if empty.is_some()
        && let Some(pure) = callback.map_or(Some(Pure::Argument(0)), |callback| callback.pure(rt))
    {
        return Ok(filled_items(rt, n, pure)?.value(rt));
    }
    abi::rooted(rt, 1, |rt, roots| {
        let out = list::with_capacity(rt, Gc::<List>::downcast(source).map_or(0, list::len))?;
        roots.set(0, out.value(rt));
        for index in 0..n {
            let index = int_value(index as i64);
            let value = if empty.is_some_and(|empty| empty.holds()) {
                Value::UNDEFINED
            } else {
                super::ops_helpers::get_elem(rt, source, index)?
            };
            let value = match callback {
                None => value,
                Some(callback) => callback.call(rt, &[value, index])?,
            };
            list::append(rt, out, value)?;
        }
        Ok(roots[0])
    })
}

/// The `n` items of an array-like source without elements for a [`Pure`] callback.
fn filled_items(rt: &mut Rt, n: usize, pure: Pure) -> PyResult<Gc<List>> {
    match pure {
        // `(_, i) => i`: the index, the second argument.
        Pure::Argument(1) => list::from_fn(rt, n, |index| int_value(index as i64)),
        // The item and any argument past the index.
        Pure::Argument(_) => list::from_fn(rt, n, |_| Value::UNDEFINED),
        Pure::Constant(value) => list::from_fn(rt, n, |_| value),
    }
}

/// Whether `Array.from(source, f)` reads `source` without running code ([`pure_from`]): an
/// exact list without holes or own properties under the builtin array iteration, or a plain
/// object without elements ([`IndexFree`](super::ops_helpers::IndexFree)) or `@@iterator`
/// whose own `length` is a number.
pub(super) fn pure_from_accepts(rt: &mut Rt, source: Value) -> bool {
    if let Some(items) = Gc::<List>::exact(source) {
        return items.header().aux() == 0 && !list::has_holes(items) && super::control::default_array_iteration(rt);
    }
    let Some(object) = Gc::<Dict>::exact(source) else { return false };
    let Ok(key) = name(rt, "length") else { return false };
    super::ops_helpers::IndexFree::of(rt, source).is_some()
        && super::control::plain_without_iterator(rt, object)
        && super::lazy_globals::own_data(rt, source, key).is_some_and(|length| length.is_int() || length.is_float())
}

/// `Array.from(source, f)` for a callback with a [`Pure`] body, when reading `source` runs no
/// code ([`pure_from_accepts`]); `None`, with nothing done, otherwise. The native answers
/// here, as do traces (`pure_call::run_pure_call`).
///
/// # Errors
/// `MemoryError` allocating the result.
pub(super) fn pure_from(rt: &mut Rt, source: Value, pure: Pure) -> PyResult<Option<Value>> {
    if !pure_from_accepts(rt, source) {
        return Ok(None);
    }
    if let Some(items) = Gc::<List>::exact(source) {
        // `f` gets each value and its index.
        return match pure {
            Pure::Argument(0) => list::copy_range(rt, items, 0, list::len(items)).map(Some),
            pure => Ok(Some(filled_items(rt, list::len(items), pure)?.value(rt))),
        };
    }
    let key = name(rt, "length")?;
    let length = super::lazy_globals::own_data(rt, source, key).expect("an accepted length");
    let n = js_to_number(rt, length)?.clamp(0.0, 4_294_967_295.0) as usize;
    Ok(Some(filled_items(rt, n, pure)?.value(rt)))
}

fn array_of(rt: &mut Rt, cls: Value, args: &[Value]) -> PyResult<Value> {
    let items = list::from_slice(rt, args)?;
    constructed_from(rt, cls, items)
}

/// `super(...)` of a class extending `Object`: the instance needs no initialization.
fn ignore_init(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// `Boolean.prototype`: `toString`, `valueOf`.
pub(super) static JS_BOOLEAN_PROTO_KEY: super::StateKey = super::StateKey::new("js.Boolean.prototype");

/// Allocates a primitive wrapper object of `class` holding `value`.
fn wrapper(rt: &mut Rt, class: Gc<Type>, value: Value) -> PyResult<Value> {
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, value);
        let object = objects::instance::new(rt, class)?;
        objects::instance::set_field(rt, object, WRAPPED, roots[0]);
        Ok(object)
    })
}

/// The primitive data of a wrapper (including a subclass or a boxed built-in prototype).
fn wrapped(rt: &Rt, value: Value, key: &'static TypeKey) -> Option<Value> {
    // These prototypes keep their properties in dictionaries for primitive property
    // lookup. As the intrinsic objects, they have their initial wrapper data too.
    if value.is_dict() {
        if std::ptr::eq(key, &JS_STRING_CTOR) && value == state_rt(rt, &JS_STRING_PROTO_KEY) {
            return Some(state_rt(rt, &JS_STRING_PROTO_DATA));
        }
        if std::ptr::eq(key, &JS_NUMBER_CTOR) && value == state_rt(rt, &JS_NUMBER_PROTO_KEY) {
            return Some(int_value(0));
        }
        if std::ptr::eq(key, &JS_BOOLEAN_CTOR) && value == state_rt(rt, &JS_BOOLEAN_PROTO_KEY) {
            return Some(Value::FALSE);
        }
        return None;
    }
    if !super::is_js_instance(rt, value, key) {
        return None;
    }
    let data = objects::instance::field(rt, value, WRAPPED);
    (!data.is_unbound()).then_some(data)
}

/// `thisStringValue(value)`: a string, or the string a `String` object wraps.
pub(super) fn string_value(rt: &Rt, value: Value) -> Option<Value> {
    if Gc::<Str>::exact(value).is_some() {
        return Some(value);
    }
    wrapped(rt, value, &JS_STRING_CTOR)
}

/// The string a `String` object (not a primitive string) wraps.
pub(super) fn string_object_data(rt: &Rt, value: Value) -> Option<Gc<Str>> {
    wrapped(rt, value, &JS_STRING_CTOR).and_then(Gc::<Str>::exact)
}

/// The BigInt a `BigInt` object wraps.
pub(super) fn bigint_object_data(rt: &Rt, value: Value) -> Option<Value> {
    wrapped(rt, value, &JS_BIGINT_WRAPPER)
}

/// The symbol a `Symbol` object wraps.
pub(super) fn symbol_object_data(rt: &Rt, value: Value) -> Option<Value> {
    wrapped(rt, value, &JS_SYMBOL_WRAPPER)
}

/// The primitive a boxed object wraps, without invoking guest code.
#[inline]
pub(super) fn wrapper_data(rt: &Rt, value: Value) -> Option<Value> {
    [&JS_STRING_CTOR, &JS_NUMBER_CTOR, &JS_BOOLEAN_CTOR, &JS_BIGINT_WRAPPER, &JS_SYMBOL_WRAPPER]
        .into_iter()
        .find_map(|key| wrapped(rt, value, key))
}

/// The number a `Number` object wraps.
pub(super) fn number_object_data(rt: &Rt, value: Value) -> Option<Value> {
    wrapped(rt, value, &JS_NUMBER_CTOR)
}

/// `thisNumberValue(value)`: a number, or the number a `Number` object wraps.
pub(super) fn number_value_of(rt: &Rt, value: Value) -> Option<Value> {
    if value.is_int() || value.is_float() {
        return Some(value);
    }
    number_object_data(rt, value)
}

/// `thisBooleanValue(value)`: a boolean, or the boolean a `Boolean` object wraps.
pub(super) fn boolean_value_of(rt: &Rt, value: Value) -> Option<bool> {
    if value.is_bool() {
        return Some(value == Value::TRUE);
    }
    wrapped(rt, value, &JS_BOOLEAN_CTOR).map(|data| data == Value::TRUE)
}

/// Whether `value` is a `Boolean` object (or an instance of a subclass).
pub(super) fn is_boolean_object(rt: &Rt, value: Value) -> bool {
    wrapped(rt, value, &JS_BOOLEAN_CTOR).is_some()
}

/// Whether `value` has an `[[ErrorData]]` slot: a JS error or a Python exception.
pub(super) fn is_error(rt: &Rt, value: Value) -> bool {
    value.is_obj() && mro::is_subtype(rt.type_of(value), rt.ty(BuiltinType::BaseException))
}

/// The intrinsic prototype a wrapper inherits from after its class members.
pub(super) fn wrapper_proto(rt: &Rt, value: Value) -> Option<Value> {
    if !value.is_obj() {
        return None;
    }
    [
        (&JS_STRING_CTOR, &JS_STRING_PROTO_KEY),
        (&JS_NUMBER_CTOR, &JS_NUMBER_PROTO_KEY),
        (&JS_BOOLEAN_CTOR, &JS_BOOLEAN_PROTO_KEY),
        (&JS_BIGINT_WRAPPER, &super::bigint::JS_BIGINT_PROTO_KEY),
        (&JS_SYMBOL_WRAPPER, &super::symbols::JS_SYMBOL_PROTO_KEY),
    ]
    .into_iter()
    .find(|(key, _)| super::is_js_instance(rt, value, key))
    .map(|(_, proto)| state_rt(rt, proto))
}

/// Whether `value` uses native expando storage and a wrapper's ordinary property protocol.
#[inline]
pub(super) fn is_native_wrapper(rt: &Rt, value: Value) -> bool {
    super::native_expando::accepts(rt, value) && wrapper_proto(rt, value).is_some()
}

/// Whether [`construct`] constructs `new class(...)` (`String`, `Number` or `Boolean`).
pub(super) fn constructs(rt: &Rt, class: Gc<Type>) -> bool {
    [&JS_STRING_CTOR, &JS_NUMBER_CTOR, &JS_BOOLEAN_CTOR].into_iter().any(|key| type_rt(rt, key) == Some(class))
}

/// `new String(v)`, `new Number(v)`, `new Boolean(v)` of the constructors themselves: their
/// wrapper objects (a call without `new` converts instead). `None` for other constructors.
pub(super) fn construct(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(class) = Gc::<Type>::downcast(ctor) else { return Ok(None) };
    let value = if type_rt(rt, &JS_STRING_CTOR) == Some(class) {
        string_of(rt, args, true)?
    } else if type_rt(rt, &JS_NUMBER_CTOR) == Some(class) {
        number_new(rt, ctor, args)?
    } else if type_rt(rt, &JS_BOOLEAN_CTOR) == Some(class) {
        Value::from_bool(js_truthy(arg(args, 0)))
    } else {
        return Ok(None);
    };
    wrapper(rt, class, value).map(Some)
}

/// `super(...)` of a class extending `String`, `Number` or `Boolean`: stores the converted
/// primitive in the instance the subclass's `__new__` allocated.
fn wrapper_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let value = if super::is_js_instance(rt, this, &JS_STRING_CTOR) {
        string_of(rt, args, true)?
    } else if super::is_js_instance(rt, this, &JS_NUMBER_CTOR) {
        number_new(rt, Value::NONE, args)?
    } else if super::is_js_instance(rt, this, &JS_BOOLEAN_CTOR) {
        Value::from_bool(js_truthy(arg(args, 0)))
    } else {
        return Ok(Value::NONE);
    };
    objects::instance::set_field(rt, this, WRAPPED, value);
    Ok(Value::NONE)
}

/// The `__new__` of a wrapper constructor called on a subclass: the instance, its primitive
/// still unset until `super(...)` runs `__init__`.
fn subclass_instance(rt: &mut Rt, cls: Value, key: &'static TypeKey) -> PyResult<Option<Value>> {
    let Some(class) = Gc::<Type>::downcast(cls) else { return Ok(None) };
    if type_rt(rt, key) == Some(class) {
        return Ok(None);
    }
    objects::instance::new(rt, class).map(Some)
}

/// The string `String(value)` (`construct`: `new String(value)`, which rejects a symbol).
fn string_of(rt: &mut Rt, args: &[Value], construct: bool) -> PyResult<Value> {
    if args.is_empty() {
        return new_str(rt, "");
    }
    if !construct && super::symbols::is_symbol(rt, args[0]) {
        return super::symbols::descriptive_string(rt, args[0]);
    }
    js_to_string(rt, args[0])
}

/// `Boolean.prototype`'s methods: they take `this` first.
static BOOLEAN_METHODS: &[MethodDef] = &super::js_receivers([
    MethodDef::method("toString", NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: boolean_to_string }),
    MethodDef::method("valueOf", NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: boolean_value }),
]);

fn this_boolean(rt: &mut Rt, args: &[Value]) -> PyResult<bool> {
    boolean_value_of(rt, args[0])
        .ok_or_else(|| type_error(rt, "Type error"))
}

fn boolean_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = this_boolean(rt, args)?;
    name(rt, if value { "true" } else { "false" })
}

fn boolean_value(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(this_boolean(rt, args)?))
}

static STRING_STATICS: &[MethodDef] = &[
    constructor(string_new),
    MethodDef::method("__init__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: wrapper_init }),
    static_fn("fromCharCode", string_from_char_code).as_intrinsic(Intrinsic::ByteCharacter),
    static_fn("fromCodePoint", string_from_code_point).as_intrinsic(Intrinsic::ByteCharacter),
    static_fn("raw", string_raw),
];

fn string_new(rt: &mut Rt, cls: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(instance) = subclass_instance(rt, cls, &JS_STRING_CTOR)? {
        return Ok(instance);
    }
    string_of(rt, args, false)
}

fn string_raw(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let raw_key = name(rt, "raw")?;
    let raw = get_prop(rt, arg(args, 0), raw_key)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, raw);
        let length_key = name(rt, "length")?;
        let count = get_prop(rt, raw, length_key)?;
        let count = js_to_number(rt, count)?.clamp(0.0, 9_007_199_254_740_991.0) as u64;
        if count == 0 {
            return new_str(rt, "");
        }
        let first = super::ops_helpers::get_elem(rt, raw, int_value(0))?;
        let first = js_to_string(rt, first)?;
        if count == 1 {
            return Ok(first);
        }
        let first = Gc::<Str>::exact(first).expect("ToString result");
        let mut result = super::utf16_units(first);
        for index in 1..count {
            if let Some(&value) = usize::try_from(index).ok().and_then(|index| args.get(index)) {
                let value = js_to_string(rt, value)?;
                append_raw_text(&mut result, value);
            }
            let item = super::ops_helpers::get_elem(rt, raw, number_value(index as f64))?;
            let item = js_to_string(rt, item)?;
            append_raw_text(&mut result, item);
        }
        from_utf16(rt, &result)
    })
}

fn append_raw_text(out: &mut Vec<u16>, value: Value) {
    let text = Gc::<Str>::exact(value).expect("ToString result");
    for point in string::code_points(text) {
        if let Ok(unit) = u16::try_from(point) {
            out.push(unit);
        } else {
            let point = point - 0x1_0000;
            out.push(0xd800 | (point >> 10) as u16);
            out.push(0xdc00 | (point & 0x3ff) as u16);
        }
    }
}

/// Both constructors return the shared character for a single immediate byte.
fn byte_character(rt: &Rt, args: &[Value]) -> Option<Value> {
    let [value] = args else { return None };
    if !value.is_int() {
        return None;
    }
    let byte = u8::try_from(value.as_int()).ok()?;
    Some(rt.shared().consts.latin1_chars[usize::from(byte)])
}

fn string_from_char_code(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(text) = byte_character(rt, args) {
        return Ok(text);
    }
    let mut units = Vec::with_capacity(args.len());
    for &value in args {
        let unit = js_to_uint32(rt, value)? as u16;
        units.push(unit);
    }
    from_utf16(rt, &units)
}

fn string_from_code_point(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(text) = byte_character(rt, args) {
        return Ok(text);
    }
    let mut points = Vec::with_capacity(args.len());
    for &value in args {
        let n = js_to_number(rt, value)?;
        if !(0.0..=1_114_111.0).contains(&n) || n.fract() != 0.0 {
            return Err(range_error(rt, format_args!("Invalid code point {}", super::ops_helpers::number_to_text(n))));
        }
        let point = n as u32;
        points.push(point);
    }
    string::from_code_points(rt, &points)
}

static NUMBER_STATICS: &[MethodDef] = &[
    constructor(number_construct),
    MethodDef::method("__init__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: wrapper_init }),
    static_fn("isNaN", number_is_nan),
    // The trace lowering applies only to guarded number arguments; all other
    // inputs retain this non-coercive static's own native semantics.
    static_fn("isFinite", number_is_finite).as_intrinsic(Intrinsic::IsFinite),
    static_fn("isInteger", number_is_integer).as_intrinsic(Intrinsic::NumberIsInteger),
    static_fn("isSafeInteger", number_is_safe_integer).as_intrinsic(Intrinsic::NumberIsSafeInteger),
];

/// `Number(value)`, or the instance of a subclass being constructed.
fn number_construct(rt: &mut Rt, cls: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(instance) = subclass_instance(rt, cls, &JS_NUMBER_CTOR)? {
        return Ok(instance);
    }
    number_new(rt, cls, args)
}

fn number_new(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if args.is_empty() {
        return Ok(int_value(0));
    }
    let value = super::ops_helpers::to_primitive(rt, args[0], super::ops_helpers::PrimitiveHint::Number)?;
    if value.is_int() || value.is_float() {
        return Ok(value);
    }
    if let Some(n) = super::bigint::integer(value) {
        return Ok(number_value(super::bigint::to_f64(rt, n)));
    }
    Ok(number_value(js_to_number(rt, value)?))
}

fn number_is_nan(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(number_of(arg(args, 0)).is_some_and(f64::is_nan)))
}

fn number_is_finite(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(number_of(arg(args, 0)).is_some_and(f64::is_finite)))
}

fn number_is_integer(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(number_of(arg(args, 0)).is_some_and(|x| x.is_finite() && x.fract() == 0.0)))
}

fn number_is_safe_integer(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(
        number_of(arg(args, 0)).is_some_and(|x| x.fract() == 0.0 && x.abs() <= 9_007_199_254_740_991.0),
    ))
}

static BOOLEAN_STATICS: &[MethodDef] = &[
    constructor(boolean_new),
    MethodDef::method("__init__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: wrapper_init }),
];

fn boolean_new(rt: &mut Rt, cls: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(instance) = subclass_instance(rt, cls, &JS_BOOLEAN_CTOR)? {
        return Ok(instance);
    }
    Ok(Value::from_bool(js_truthy(arg(args, 0))))
}

// ---------------------------------------------------------------------------------------
// Errors.
// ---------------------------------------------------------------------------------------

static ERROR_METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: error_init }),
    MethodDef::method("toString", NativeFn::NoArgs(error_text)),
    MethodDef::method("__str__", NativeFn::NoArgs(error_message)),
    MethodDef::getset("stack", error_stack, error_set_stack),
    static_fn("isError", error_is_error).with_js_length(1),
    static_fn("captureStackTrace", error_capture_stack_trace).with_js_length(2),
    static_fn("appendStackTrace", error_append_stack_trace).with_js_length(2),
];

/// `Error.prepareStackTrace`'s initial value (Bun's `ErrorPrepareStackTrace`): self-hosted,
/// it formats `CallSite`s (JS objects), so no `NativeSig`.
static DEFAULT_PREPARE_DEF: MethodDef =
    MethodDef::method("ErrorPrepareStackTrace", NativeFn::Positional { min: 0, max: 2, f: error_default_prepare })
        .with_js_length(2);

fn error_default_prepare(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    super::selfhosted::call(rt, "defaultPrepareStackTrace", &[arg(args, 0), arg(args, 1)])
}

/// `Error.prepareStackTrace` when it is a function other than the initial one: the stack
/// is its result for the error and the frames' `CallSite`s.
fn custom_prepare(rt: &mut Rt) -> PyResult<Option<Value>> {
    let constructor = registered(rt, &JS_ERROR_TYPE)?.value(rt);
    let key = name(rt, "prepareStackTrace")?;
    let prepare = get_prop(rt, constructor, key)?;
    let default = objects::descr::native_def(prepare).is_some_and(|def| core::ptr::eq(def, &DEFAULT_PREPARE_DEF));
    Ok((is_callable(rt, prepare) && !default).then_some(prepare))
}

/// Captured pairs keep no frame or locals alive. A physical (or JIT-inlined) frame
/// has an unsigned word offset; its bitwise complement marks an async await site.
fn stack_frames(frames: &[Value]) -> impl Iterator<Item = (Gc<crate::code::Code>, u32, bool)> + '_ {
    frames.chunks_exact(2).filter_map(|pair| {
        let code = Gc::<crate::code::Code>::downcast(pair[0])?;
        if !pair[1].is_int() { return None; }
        let offset = pair[1].as_int();
        let asynchronous = offset < 0;
        let pc = u32::try_from(if asynchronous { !offset } else { offset }).ok()?;
        Some((code, pc, asynchronous))
    })
}

/// The captured pairs as `CallSite` records:
/// `[functionName, fileName, line, column, toplevel, async]`.
fn frame_records(rt: &mut Rt, frames: &[Value]) -> PyResult<Value> {
    let out = list::with_capacity(rt, frames.len() / 2)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        for (code, pc, asynchronous) in stack_frames(frames) {
            let location = code.location(pc);
            let function = Gc::<Str>::exact(code.name()).map_or_default(rust_text);
            let toplevel = function == "<module>";
            let shown = if toplevel { new_str(rt, "")? } else { code.name() };
            let record = list::from_slice(rt, &[
                shown,
                code.filename(),
                int_value(i64::from(location.line)),
                int_value(i64::from(location.col) + 1),
                Value::from_bool(toplevel),
                Value::from_bool(asynchronous),
            ])?;
            list::append(rt, out, record)?;
        }
        Ok(roots[0])
    })
}

/// The stack of `target` from the captured `frames`: the custom `Error.prepareStackTrace`'s
/// result, or the default text under `heading`.
fn render_stack(rt: &mut Rt, target: Value, heading: Value, frames: &[Value]) -> PyResult<Value> {
    match custom_prepare(rt)? {
        Some(prepare) => prepared_stack(rt, target, prepare, frames),
        None => format_stack(rt, heading, frames),
    }
}

/// `prepare(target, callSites)` for the captured `frames`.
fn prepared_stack(rt: &mut Rt, target: Value, prepare: Value, frames: &[Value]) -> PyResult<Value> {
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, prepare);
        let records = frame_records(rt, frames)?;
        roots.set(1, records);
        super::selfhosted::call(rt, "prepareStackTrace", &[target, roots[0], roots[1]])
    })
}

/// `Error.appendStackTrace(source, destination)` (Bun): moves `source`'s captured frames to
/// the end of `destination`'s, leaving `source.stack` undefined. A `destination` whose stack
/// was already rendered keeps it.
fn error_append_stack_trace(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (source, destination) = (arg(args, 0), arg(args, 1));
    let error = registered(rt, &JS_ERROR_TYPE)?;
    let is_error = |rt: &Rt, value: Value| value.is_obj() && mro::is_subtype(rt.type_of(value), error);
    if !is_error(rt, source) || !is_error(rt, destination) {
        return Err(type_error(rt, "First & second argument must be an Error object"));
    }
    if source == destination {
        return Ok(Value::UNDEFINED);
    }
    let (Some(target_storage), Some(source_storage)) = (attrs::existing_dict(rt, destination), attrs::existing_dict(rt, source))
    else {
        return Ok(Value::UNDEFINED);
    };
    let Some(target) = slot_value(rt, target_storage, &STACK_SLOT)?.and_then(Gc::<Tuple>::downcast) else {
        return Ok(Value::UNDEFINED);
    };
    let Some(moved) = slot_value(rt, source_storage, &STACK_SLOT)?.and_then(Gc::<Tuple>::downcast) else {
        return Ok(Value::UNDEFINED);
    };
    let mut joined = tuple::as_slice(&target).to_vec();
    joined.extend_from_slice(tuple::as_slice(&moved));
    let joined = tuple::from_slice(rt, &joined)?;
    let captured = state_rt(rt, &STACK_SLOT);
    dict::setitem(rt, target_storage, captured, joined)?;
    dict::setitem(rt, source_storage, captured, Value::UNDEFINED)?;
    Ok(Value::UNDEFINED)
}

/// The JS error classes, most derived first (for naming instances).
static ERROR_CLASSES: [(&TypeKey, &str); 7] = [
    (&JS_TYPE_ERROR_TYPE, "TypeError"),
    (&JS_RANGE_ERROR_TYPE, "RangeError"),
    (&JS_REFERENCE_ERROR_TYPE, "ReferenceError"),
    (&JS_SYNTAX_ERROR_TYPE, "SyntaxError"),
    (&super::JS_URI_ERROR_TYPE, "URIError"),
    (&super::JS_EVAL_ERROR_TYPE, "EvalError"),
    (&JS_ERROR_TYPE, "Error"),
];

/// Creates `Error` (an `Exception` subclass) and its subclasses.
fn install_errors(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let exception = rt.ty(BuiltinType::Exception);
    let error = super::native_expando::new_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "Error",
            module: "js",
            doc: Some("The JavaScript Error class."),
            layout: exception.layout(),
            flags: TypeFlags::BASE_TYPE,
            methods: ERROR_METHODS,
        },
        &[exception],
    )?;
    super::vm_of(rt).register_type(&JS_ERROR_TYPE, error);
    let class = error.value(rt);
    let prototype = dict::new(rt)?;
    let storage = Gc::<Dict>::exact(prototype).expect("fresh dict");
    let shown = new_str(rt, "Error")?;
    put(rt, storage, "name", shown)?;
    put(rt, storage, "constructor", class)?;
    let empty = new_str(rt, "")?;
    put(rt, storage, "message", empty)?;
    let namespace = type_namespace(error);
    put(rt, namespace, "prototype", prototype)?;
    put(rt, namespace, "stackTraceLimit", int_value(10))?;
    let prepare = objects::descr::new_native_function(rt, &DEFAULT_PREPARE_DEF, Value::NONE)?;
    put(rt, namespace, "prepareStackTrace", prepare)?;
    for slot in [&STACK_SLOT, &SITE_SLOT, &OVERFLOW_SLOT] {
        let object = rt.ty(BuiltinType::Object);
        let key = objects::instance::new(rt, object)?;
        super::vm_of(rt).set_state(slot, key);
    }
    init_error_layouts(rt)?;
    put(rt, globals, "Error", class)?;
    for &(key, class_name) in &ERROR_CLASSES[..ERROR_CLASSES.len() - 1] {
        let type_error_bases = [error, rt.ty(BuiltinType::TypeError)];
        let bases = if core::ptr::eq(key, &JS_TYPE_ERROR_TYPE) {
            type_error_bases.as_slice()
        } else {
            core::slice::from_ref(&error)
        };
        let ty = super::native_expando::new_type(
            rt,
            &typeops::StaticTypeSpec {
                name: class_name,
                module: "js",
                doc: None,
                layout: error.layout(),
                flags: TypeFlags::BASE_TYPE,
                methods: &[],
            },
            bases,
        )?;
        super::vm_of(rt).register_type(key, ty);
        let class = ty.value(rt);
        let key = new_str(rt, class_name)?;
        dict::setitem(rt, globals, key, class)?;
    }
    Ok(())
}

fn error_is_error(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    Ok(Value::from_bool(mro::is_subtype(
        rt.type_of(value),
        rt.ty(BuiltinType::BaseException),
    )))
}

/// An error's captured stack, kept in its instance dict under keys that are neither strings
/// nor symbols, so no JS property access can name, read or overwrite them: [`STACK_SLOT`]'s
/// key holds the frames (code/offset pairs) until `stack` is first read, then its text.
/// Once the frames are gone, [`SITE_SLOT`]'s key keeps the construct site (line, column,
/// URL) of their innermost frame, and it stays as the marker of an error whose stack was
/// captured after the slot became ordinary properties ([`materialize_stack`]). JS sees the
/// own non-enumerable writable data properties [`STACK_KEYS`] instead, derived on demand
/// while the stack slot exists.
static STACK_SLOT: super::StateKey = super::StateKey::new("js.Error.stackSlot");
/// The key of an error's construct site; see [`STACK_SLOT`].
static SITE_SLOT: super::StateKey = super::StateKey::new("js.Error.siteSlot");
/// The original frames of an engine-raised stack overflow, even when `stack` was read.
static OVERFLOW_SLOT: super::StateKey = super::StateKey::new("js.Error.overflowSlot");

// Immutable key tables for fresh exact Error instances. The stack slot is a private
// object, not a string, so this is a general dict layout (not a JS literal shape).
static ERROR_OWN_KEYS: super::StateKey = super::StateKey::new("js.Error.ownKeys");
static ERROR_MESSAGE_FLAGS: super::StateKey = super::StateKey::new("js.Error.messageFlags");
/// The literal shape (as an int) of the descriptor table [`ERROR_MESSAGE_FLAGS`] makes:
/// exactly `message`'s attributes.
static ERROR_MESSAGE_SHAPE: super::StateKey = super::StateKey::new("js.Error.messageShape");

fn init_error_layouts(rt: &mut Rt) -> PyResult<()> {
    let message = name(rt, "message")?;
    let captured = state_rt(rt, &STACK_SLOT);
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, dict::new(rt)?);
        let storage = Gc::<Dict>::exact(roots[0]).expect("fresh dict");
        dict::setitem(rt, storage, message, Value::NONE)?;
        dict::setitem(rt, storage, captured, Value::NONE)?;
        let own = dict::frozen_from_dict(rt, storage)?;
        super::vm_of(rt).set_state(&ERROR_OWN_KEYS, own);
        let metadata = dict::literal_template(rt, [message].into_iter())?;
        super::vm_of(rt).set_state(&ERROR_MESSAGE_FLAGS, metadata);
        let template = Gc::<dict::FrozenDict>::downcast(metadata).expect("Error descriptor template");
        let sample = dict::from_literal_template(rt, template, &[Value::NONE])?;
        let shape = Gc::<Dict>::exact(sample).expect("fresh dict").shape.get();
        super::vm_of(rt).set_state(&ERROR_MESSAGE_SHAPE, int_value(i64::from(shape)));
        Ok(())
    })
}

/// The own keys a captured error stack shows, in Bun's order.
const STACK_KEYS: [&str; 6] = ["originalLine", "originalColumn", "line", "column", "sourceURL", "stack"];

/// Whether the instance-dict key `key` is one of an error's private stack slots.
pub(super) fn is_stack_slot(rt: &Rt, key: Value) -> bool {
    key == state_rt(rt, &STACK_SLOT) || key == state_rt(rt, &SITE_SLOT)
        || key == state_rt(rt, &OVERFLOW_SLOT)
}

/// Whether `key` is the frames slot ([`STACK_SLOT`]), whose place the stack properties take
/// among an error's own keys.
pub(super) fn is_stack_slot_primary(rt: &Rt, key: Value) -> bool {
    key == state_rt(rt, &STACK_SLOT)
}

/// Whether `key` names one of the own properties a captured stack shows.
/// A string key a JS store treats specially, told with one look at the key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StoreKey {
    /// One of an error's [`STACK_KEYS`].
    Stack,
    /// `__proto__`, whose `Object.prototype` setter a class instance's store must run.
    Proto,
}

/// What [`StoreKey`] `key` is, if any.
pub(super) fn store_key(key: Value) -> Option<StoreKey> {
    let text = Gc::<Str>::exact(key)?;
    let units = string::narrow_units(&text)?;
    if units == b"__proto__" {
        return Some(StoreKey::Proto);
    }
    STACK_KEYS.iter().any(|name| units == name.as_bytes()).then_some(StoreKey::Stack)
}

pub(super) fn is_stack_key(key: Value) -> bool {
    Gc::<Str>::exact(key).is_some_and(|text| {
        string::narrow_units(&text).is_some_and(|units| STACK_KEYS.iter().any(|name| units == name.as_bytes()))
    })
}

fn slot_value(rt: &mut Rt, storage: Gc<Dict>, slot: &'static super::StateKey) -> PyResult<Option<Value>> {
    let key = state_rt(rt, slot);
    dict::lookup(rt, storage, key)
}

/// The keys `storage` (an error's instance dict) shows for its unmaterialized stack slot:
/// [`STACK_KEYS`] less any it holds as ordinary entries. `None` without a stack slot.
pub(super) fn virtual_stack_keys(rt: &mut Rt, storage: Gc<Dict>) -> PyResult<Option<Vec<Value>>> {
    if slot_value(rt, storage, &STACK_SLOT)?.is_none() {
        return Ok(None);
    }
    let mut keys = Vec::with_capacity(STACK_KEYS.len());
    for text in STACK_KEYS {
        let key = name(rt, text)?;
        if dict::lookup(rt, storage, key)?.is_none() {
            keys.push(key);
        }
    }
    Ok(Some(keys))
}

/// The construct site of `frames` (code/offset pairs, innermost first): 1-based line and
/// column and the file, or `undefined` for each without a frame.
fn frames_site(frames: &[Value]) -> [Value; 3] {
    if let Some((code, pc, _)) = stack_frames(frames).next() {
        let location = code.location(pc);
        let file = code.filename();
        return [int_value(i64::from(location.line)), int_value(i64::from(location.col) + 1), file];
    }
    [Value::UNDEFINED; 3]
}

/// The construct site of the error with instance dict `storage`, recording it in
/// `__js_site__` while the frames still exist.
fn error_site(rt: &mut Rt, storage: Gc<Dict>) -> PyResult<[Value; 3]> {
    if let Some(site) = slot_value(rt, storage, &SITE_SLOT)?.and_then(Gc::<Tuple>::exact)
        && let &[line, column, file] = tuple::as_slice(&site)
    {
        return Ok([line, column, file]);
    }
    let Some(frames) = slot_value(rt, storage, &STACK_SLOT)?.and_then(Gc::<Tuple>::exact) else {
        return Ok([Value::UNDEFINED; 3]);
    };
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, frames.value(rt));
        let site = frames_site(tuple::as_slice(&frames));
        let record = tuple::from_slice(rt, &site)?;
        let key = state_rt(rt, &SITE_SLOT);
        dict::setitem(rt, storage, key, record)?;
        Ok(site)
    })
}

/// `obj[key]` for a stack property an error shows only through its stack slot (`stack`
/// itself reads through the class's accessor); `None` otherwise.
pub(super) fn virtual_stack_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Value>> {
    if !is_stack_key(key) {
        return Ok(None);
    }
    let Some(storage) = attrs::existing_dict(rt, obj) else { return Ok(None) };
    if slot_value(rt, storage, &STACK_SLOT)?.is_none() || dict::lookup(rt, storage, key)?.is_some() {
        return Ok(None);
    }
    let text = Gc::<Str>::exact(key).expect("a stack key");
    if super::str_is(text, "stack") {
        return error_stack(rt, obj).map(Some);
    }
    let [line, column, file] = error_site(rt, storage)?;
    Ok(Some(if super::str_is(text, "sourceURL") {
        file
    } else if super::str_is(text, "line") || super::str_is(text, "originalLine") {
        line
    } else {
        column
    }))
}

/// Turns the stack slot of the error `obj` into its ordinary own properties [`STACK_KEYS`]
/// (writable, non-enumerable, configurable) at the slot's place among its own keys, before a
/// JS store, definition or deletion of one of them. `__js_site__` stays as the marker.
pub(super) fn materialize_stack(rt: &mut Rt, obj: Value) -> PyResult<()> {
    let Some(storage) = attrs::existing_dict(rt, obj) else { return Ok(()) };
    if slot_value(rt, storage, &STACK_SLOT)?.is_none() {
        return Ok(());
    }
    abi::rooted(rt, 4, |rt, roots| {
        roots.set(0, obj);
        let [line, column, file] = error_site(rt, storage)?;
        let site = tuple::from_slice(rt, &[line, column, file])?;
        roots.set(1, site);
        let stack = error_stack(rt, obj)?;
        roots.set(2, stack);
        // The keys after the slot move behind the new properties to keep their order.
        let slot_key = state_rt(rt, &STACK_SLOT);
        let mut after = Vec::new();
        let mut seen = false;
        let mut cursor = 0;
        while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
            if key == slot_key {
                seen = true;
            } else if seen && !is_stack_slot(rt, key) {
                after.push(key);
            }
        }
        let keys = list::from_slice(rt, &after)?;
        roots.set(3, keys);
        dict::delitem(rt, storage, slot_key)?;
        let hidden = properties::Attributes { writable: true, enumerable: false, configurable: true };
        for (text, value) in STACK_KEYS.iter().zip([line, column, line, column, file, stack]) {
            let key = name(rt, text)?;
            if dict::lookup(rt, storage, key)?.is_none() {
                properties::install_data(rt, storage, key, value, hidden)?;
            }
        }
        let keys = Gc::<List>::exact(keys).expect("a fresh list");
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).expect("a key");
            // Reorder the existing entry, not the property: deleting it also
            // removes descriptor metadata, including accessor getter/setter pairs.
            dict::move_to_end(rt, storage, key, true)?;
        }
        let site_key = state_rt(rt, &SITE_SLOT);
        dict::setitem(rt, storage, site_key, site)
    })
}

/// `error.stack`: an own `stack`, else the captured frames formatted on first read and then
/// kept; `undefined` once deleted; a Python exception's message and traceback.
pub(super) fn error_stack(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let stack_key = name(rt, "stack")?;
    if let Some(storage) = attrs::existing_dict(rt, this) {
        if let Some(own) = dict::lookup(rt, storage, stack_key)? {
            return Ok(own);
        }
        if let Some(value) = slot_value(rt, storage, &STACK_SLOT)? {
            let Some(frames) = Gc::<Tuple>::downcast(value) else { return Ok(value) };
            return abi::rooted(rt, 2, |rt, roots| {
                roots.set(0, value);
                error_site(rt, storage)?;
                let heading = error_text(rt, this)?;
                let text = format_stack(rt, heading, tuple::as_slice(&frames))?;
                roots.set(1, text);
                let captured = state_rt(rt, &STACK_SLOT);
                // A `prepareStackTrace` reading `error.stack` sees the default text.
                dict::setitem(rt, storage, captured, text)?;
                let stack = match custom_prepare(rt)? {
                    Some(prepare) => prepared_stack(rt, this, prepare, tuple::as_slice(&frames))?,
                    None => text,
                };
                roots.set(1, stack);
                dict::setitem(rt, storage, captured, stack)?;
                Ok(stack)
            });
        }
        if slot_value(rt, storage, &SITE_SLOT)?.is_some() {
            return Ok(Value::UNDEFINED);
        }
    }
    let key = name(rt, "__traceback__")?;
    let traceback = attribute::getattr(rt, this, key)?;
    let message = error_text(rt, this)?;
    if traceback.is_none() {
        return Ok(message);
    }
    let frames = crate::traceback::format_traceback_plain(super::vm_of(rt), traceback);
    let message = Gc::<Str>::exact(message).map_or_default(rust_text);
    new_str(rt, &format!("{message}\n{frames}"))
}

/// `error.stack = value` (a writable data property in V8 and JSC) and `delete error.stack`,
/// which removes the own property.
fn error_set_stack(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let stack_key = name(rt, "stack")?;
    let Some(value) = value else {
        materialize_stack(rt, this)?;
        if let Some(storage) = attrs::existing_dict(rt, this)
            && dict::lookup(rt, storage, stack_key)?.is_some()
        {
            dict::delitem(rt, storage, stack_key)?;
            properties::forget(rt, storage, stack_key)?;
        }
        return Ok(());
    };
    let Some(storage) = attrs::instance_dict(rt, this)? else { return Ok(()) };
    if dict::lookup(rt, storage, stack_key)?.is_none() && slot_value(rt, storage, &STACK_SLOT)?.is_some() {
        // The text replaces the frames; the site survives them.
        error_site(rt, storage)?;
        let captured = state_rt(rt, &STACK_SLOT);
        return dict::setitem(rt, storage, captured, value);
    }
    let hidden = properties::Attributes { writable: true, enumerable: false, configurable: true };
    if dict::lookup(rt, storage, stack_key)?.is_some() {
        return dict::setitem(rt, storage, stack_key, value);
    }
    properties::install_data(rt, storage, stack_key, value, hidden)
}

/// Capture only code/offset pairs, not frames or locals. The default ten frames fit
/// on the native stack; an explicitly larger limit may require scratch storage.
fn with_stack_snapshot(
    rt: &mut Rt,
    skip_through: Value,
    inline: &[Value],
    finish: impl FnOnce(&mut Rt, &[Value]) -> PyResult<Value>,
) -> PyResult<Value> {
    let key = name(rt, "stackTraceLimit")?;
    let constructor = registered(rt, &JS_ERROR_TYPE)?.value(rt);
    let limit = attribute::getattr_opt(rt, constructor, key)?
        .and_then(number_of)
        .unwrap_or_default()
        .max(0.0) as usize;
    with_stack_snapshot_limit(rt, limit, skip_through, inline, finish)
}

fn with_stack_snapshot_limit(
    rt: &mut Rt,
    limit: usize,
    skip_through: Value,
    inline: &[Value],
    finish: impl FnOnce(&mut Rt, &[Value]) -> PyResult<Value>,
) -> PyResult<Value> {
    let vm = super::vm_of(rt);
    let job = super::host::stack_job(vm);
    let mut frames = vm.python_frames().take_while(|frame| {
        !job.is_some_and(|(boundary, _)| frame.base.addr() == boundary)
    });
    if !skip_through.is_undefined() && !frames.any(|frame| frame.function.value(&vm.rt) == skip_through) {
        return finish(rt, &[]);
    }
    // A self-hosted builtin's frame is no JS caller.
    let builtin = |code: Gc<crate::code::Code>| code.jit_policy().contains(crate::code::JitPolicy::NATIVE_BUILTIN);
    let mut pairs = StackPairs { slots: [Value::NONE; 20], spill: Vec::new(), used: 0, wanted: limit };
    'walk: {
        if limit == 0 {
            break 'walk;
        }
        for pair in inline.chunks_exact(2) {
            if !Gc::<crate::code::Code>::downcast(pair[0]).is_some_and(builtin) && pairs.push(pair[0], pair[1]) {
                break 'walk;
            }
        }
        for frame in frames {
            let code = frame.function.code();
            if !builtin(code) && pairs.push(code.value(&vm.rt), int_value(i64::from(frame.offset()))) {
                break 'walk;
            }
        }
        let mut target = job.map(|(_, target)| target);
        while let Some((driver, frame)) = target.and_then(|target| super::asyncfn::stack_awaiter(&vm.rt, target)) {
            target = Some(driver);
            let code = frame.func().code();
            if !builtin(code) && pairs.push(code.value(&vm.rt), int_value(!i64::from(frame.yield_pc()))) {
                break 'walk;
            }
        }
    }
    finish(rt, pairs.as_slice())
}

/// The (code, offset) pairs [`with_stack_snapshot_limit`] collects: the default ten in
/// place, those of a larger limit in a vector.
struct StackPairs {
    slots: [Value; 20],
    spill: Vec<Value>,
    used: usize,
    /// Pairs still to collect before the limit is reached.
    wanted: usize,
}

impl StackPairs {
    /// Adds one pair; `true` when it was the last one wanted.
    fn push(&mut self, code: Value, offset: Value) -> bool {
        if let Some(pair) = self.slots.get_mut(self.used..).and_then(<[Value]>::first_chunk_mut) {
            *pair = [code, offset];
        } else {
            if self.spill.is_empty() {
                self.spill.extend_from_slice(&self.slots);
            }
            self.spill.extend([code, offset]);
        }
        self.used += 2;
        self.wanted -= 1;
        self.wanted == 0
    }

    fn as_slice(&self) -> &[Value] {
        if self.spill.is_empty() { &self.slots[..self.used] } else { &self.spill }
    }
}

fn format_stack(rt: &mut Rt, heading: Value, frames: &[Value]) -> PyResult<Value> {
    let mut text = Gc::<Str>::exact(heading).map_or_default(rust_text);
    for (code, pc, asynchronous) in stack_frames(frames) {
        let location = code.location(pc);
        let filename = Gc::<Str>::exact(code.filename()).map_or_default(rust_text);
        let function = Gc::<Str>::exact(code.name()).map_or_default(rust_text);
        let column = location.col + 1;
        let prefix = if asynchronous { "async " } else { "" };
        if function == "<module>" {
            let _ = write!(text, "\n    at {prefix}{filename}:{}:{column}", location.line);
        } else {
            let _ = write!(text, "\n    at {prefix}{function} ({filename}:{}:{column})", location.line);
        }
    }
    new_str(rt, &text)
}

fn error_capture_stack_trace(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    if is_primitive(target) {
        return Err(type_error(rt, "Error.captureStackTrace target must be an object"));
    }
    let constructor = arg(args, 1);
    let skip_through = if is_callable(rt, constructor) { constructor } else { Value::UNDEFINED };
    let error = registered(rt, &JS_ERROR_TYPE)?;
    let is_error = mro::is_subtype(rt.type_of(target), error);
    if is_error {
        let frames = with_stack_snapshot(rt, skip_through, &[], tuple::from_slice)?;
        return abi::rooted(rt, 2, |rt, roots| {
            roots.set(0, frames);
            roots.set(1, target);
            let Some(storage) = attrs::instance_dict(rt, target)? else { return Ok(Value::UNDEFINED) };
            let stack_key = name(rt, "stack")?;
            let site_key = state_rt(rt, &SITE_SLOT);
            if dict::lookup(rt, storage, stack_key)?.is_some()
                || (dict::lookup(rt, storage, site_key)?.is_some() && slot_value(rt, storage, &STACK_SLOT)?.is_none())
            {
                // Its stack is already ordinary properties: refresh them.
                let frames_tuple = Gc::<Tuple>::exact(frames).expect("frames");
                let [line, column, file] = frames_site(tuple::as_slice(&frames_tuple));
                let heading = error_text(rt, target)?;
                let stack = render_stack(rt, target, heading, tuple::as_slice(&frames_tuple))?;
                for (text, value) in STACK_KEYS.iter().zip([line, column, line, column, file, stack]) {
                    let key = name(rt, text)?;
                    set_prop(rt, target, key, value)?;
                }
                return Ok(Value::UNDEFINED);
            }
            if dict::lookup(rt, storage, site_key)?.is_some() {
                dict::delitem(rt, storage, site_key)?;
            }
            let captured = state_rt(rt, &STACK_SLOT);
            dict::setitem(rt, storage, captured, frames)?;
            Ok(Value::UNDEFINED)
        });
    }
    let heading = name(rt, "Error")?;
    let (site, stack) = with_stack_snapshot(rt, skip_through, &[], |rt, frames| {
        let [line, column, _] = frames_site(frames);
        let stack = render_stack(rt, target, heading, frames)?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, stack);
            let site = tuple::from_slice(rt, &[line, column, stack])?;
            Ok(site)
        })
    })
    .map(|record| {
        let record = Gc::<Tuple>::exact(record).expect("site and stack");
        ([tuple::item(record, 0), tuple::item(record, 1)], tuple::item(record, 2))
    })?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, target);
        roots.set(1, stack);
        if let Some(storage) = Gc::<Dict>::downcast(target) {
            let hidden = properties::Attributes { writable: true, enumerable: false, configurable: true };
            for (text, value) in [("originalLine", site[0]), ("originalColumn", site[1]), ("stack", stack)] {
                let key = name(rt, text)?;
                properties::install_data(rt, storage, key, value, hidden)?;
            }
        } else {
            let key = name(rt, "stack")?;
            set_prop(rt, target, key, stack)?;
        }
        Ok(Value::UNDEFINED)
    })
}

/// `new Error(message?, options?)`: sets `message` and `cause`.
fn error_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    init_error(rt, this, args, &[])
}

fn init_error(rt: &mut Rt, this: Value, args: &[Value], inline: &[Value]) -> PyResult<Value> {
    if init_fresh_error(rt, this, args, inline)? {
        return Ok(Value::NONE);
    }
    let message = match arg(args, 0) {
        v if v.is_undefined() => new_str(rt, "")?,
        v => js_to_string(rt, v)?,
    };
    // `message` and `cause` are own non-enumerable data properties; `name` is inherited
    // from the class's prototype.
    let hidden = properties::Attributes { writable: true, enumerable: false, configurable: true };
    let message_key = name(rt, "message")?;
    if !arg(args, 0).is_undefined() {
        if let Some(storage) = attrs::instance_dict(rt, this)? {
            properties::install_data(rt, storage, message_key, message, hidden)?;
        } else {
            attribute::setattr(rt, this, message_key, message)?;
        }
    }
    let options = arg(args, 1);
    if Gc::<Dict>::downcast(options).is_some() {
        let cause_key = name(rt, "cause")?;
        if let Some(options) = Gc::<Dict>::downcast(options)
            && let Some(cause) = dict::lookup(rt, options, cause_key)?
        {
            match attrs::instance_dict(rt, this)? {
                Some(storage) => properties::install_data(rt, storage, cause_key, cause, hidden)?,
                None => attribute::setattr(rt, this, cause_key, cause)?,
            }
        }
    }
    let args_tuple = tuple::from_slice(rt, &[message])?;
    let args_key = name(rt, "args")?;
    attribute::setattr(rt, this, args_key, args_tuple)?;
    let stack = with_stack_snapshot(rt, Value::UNDEFINED, inline, tuple::from_slice)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, stack);
        if let Some(storage) = attrs::instance_dict(rt, this)? {
            let captured = state_rt(rt, &STACK_SLOT);
            dict::setitem(rt, storage, captured, roots[0])?;
        }
        Ok(Value::NONE)
    })
}

/// Bun's message for exhaustion of either the VM stack or the native stack.
const STACK_OVERFLOW_MESSAGE: &str = "Maximum call stack size exceeded.";

/// Raises the intrinsic `RangeError` without calling user code on the exhausted stack.
#[cold]
pub(crate) fn raise_stack_overflow(rt: &mut Rt) -> objects::Raised {
    let error = abi::rooted(rt, 3, |rt, roots| {
        let class = registered(rt, &JS_RANGE_ERROR_TYPE)?;
        let text = new_str(rt, STACK_OVERFLOW_MESSAGE)?;
        roots.set(0, text);
        let error = objects::exceptions::construct_allocating(rt, class, &[text])?;
        roots.set(1, error);
        let limit = plain_stack_limit(rt)?.unwrap_or(0);
        let frames = with_stack_snapshot_limit(rt, limit, Value::UNDEFINED, &[], captured_frames)?;
        roots.set(2, frames);
        fill_fresh_error(rt, error, Some(text), frames)?;
        let storage = attrs::existing_dict(rt, error).expect("initialized error has an instance dict");
        let key = state_rt(rt, &OVERFLOW_SLOT);
        dict::setitem(rt, storage, key, frames)?;
        Ok(error)
    });
    super::js_error::raise(rt, error)
}

/// The Bun CLI diagnostic, only for a genuine engine-raised overflow.
pub(crate) fn format_stack_overflow(rt: &mut Rt, error: Value) -> Option<String> {
    if type_rt(rt, &JS_RANGE_ERROR_TYPE)? != rt.type_of(error) {
        return None;
    }
    let storage = attrs::existing_dict(rt, error)?;
    let key = state_rt(rt, &OVERFLOW_SLOT);
    let frames = dict::lookup(rt, storage, key).inspect_err(|_| rt.clear_exception()).ok()?
        .and_then(Gc::<Tuple>::exact)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, error);
        roots.set(1, frames.value(rt));
        let frames = tuple::as_slice(&frames);
        let mut text = String::new();
        let mut site = None;
        if let Some((code, pc, _)) = stack_frames(frames).next() {
            let location = code.location(pc);
            let file = overflow_filename(&code);
            if let Ok(source) = std::fs::read_to_string(file)
                && location.line != 0
            {
                let line = location.line as usize;
                let start = line.saturating_sub(6);
                let width = line.to_string().len();
                for (i, row) in source.lines().enumerate().take(line).skip(start) {
                    let _ = writeln!(text, "{:>width$} | {row}", i + 1);
                    if i + 1 == line {
                        let column = overflow_column(row, location.col);
                        let caret = width + 3 + column as usize;
                        let _ = writeln!(text, "{:caret$}^", "");
                        site = Some((code.filename(), location.line, location.col, column));
                    }
                }
            }
        }
        let heading = match error_text(rt, error) {
            Ok(value) => Gc::<Str>::exact(value).map_or_default(rust_text),
            Err(_) => {
                rt.clear_exception();
                format!("RangeError: {STACK_OVERFLOW_MESSAGE}")
            }
        };
        let _ = writeln!(text, "{heading}");
        for (code, pc, asynchronous) in stack_frames(frames) {
            let location = code.location(pc);
            let file = overflow_filename(&code);
            let function = Gc::<Str>::exact(code.name()).map_or_default(rust_text);
            let prefix = if asynchronous { "async " } else { "" };
            let line = location.line;
            let column = match site {
                Some((file, at, original, mapped))
                    if code.filename() == file && line == at && location.col == original => mapped,
                _ => location.col,
            } + 1;
            if function == "<module>" {
                let _ = writeln!(text, "      at {prefix}{file}:{line}:{column}");
            } else if function == "__init__" && code.has_flags(CodeFlags::JS | CodeFlags::METHOD)
                && !code.has_flags(CodeFlags::JS_THIS)
            {
                let qualifier = Gc::<Str>::exact(code.qualname()).map_or_default(rust_text);
                let class = qualifier.rsplit('.').nth(1).unwrap_or(&qualifier);
                let _ = writeln!(text, "      at {prefix}new {class} ({file}:{line}:{column})");
            } else {
                let _ = writeln!(text, "      at {prefix}{function} ({file}:{line}:{column})");
            }
        }
        let platform = match std::env::consts::OS {
            "macos" => "macOS",
            "linux" => "Linux",
            "windows" => "Windows",
            os => os,
        };
        let arch = match std::env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "x64",
            arch => arch,
        };
        // The version exposed by the bundled Bun and process modules.
        let _ = writeln!(text, "\nBun v1.4.4 ({platform} {arch})");
        Some(text)
    })
}

fn overflow_filename(code: &crate::code::Code) -> String {
    let name = Gc::<Str>::exact(code.filename()).map_or_default(rust_text);
    if name.starts_with('<') || name.contains(':') {
        name
    } else {
        super::resolve::absolute(&name)
    }
}

/// Bytecode positions for `new C()` name `C`; Bun points at the preceding `new`.
fn overflow_column(row: &str, column: u32) -> u32 {
    let Some(prefix) = row.get(..column as usize) else { return column };
    let Some(before_new) = prefix.trim_end().strip_suffix("new") else { return column };
    if before_new.len() + 3 == prefix.len()
        || before_new.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$')
    {
        return column;
    }
    u32::try_from(before_new.len()).unwrap_or(column)
}

/// Whether `ctor` is an immutable, registered Error constructor (not a user subclass).
pub fn exact_error_constructor(rt: &Rt, ctor: Value) -> bool {
    Gc::<Type>::downcast(ctor).is_some_and(|class| {
        ERROR_CLASSES.iter().any(|(key, _)| type_rt(rt, key) == Some(class))
    })
}

/// Whether the trace leaf [`trace_new_error`] constructs instances of `ctor`: an exact Error
/// constructor whose `__new__` only allocates. Never runs Python or raises.
pub fn trace_error_constructor(rt: &Rt, ctor: Value) -> Option<Gc<Type>> {
    let class = Gc::<Type>::downcast(ctor)?;
    if !exact_error_constructor(rt, ctor) || !objects::exceptions::new_allocates(rt, class) {
        return None;
    }
    let init = class.slot(objects::Slot::Init)?;
    let error = type_rt(rt, &JS_ERROR_TYPE)?;
    let base = rt.ty(BuiltinType::BaseException);
    let args = Gc::<Str>::downcast(rt.name(objects::Name::Args))?;
    // The fast constructor initializes the args field itself. A redefined initializer or
    // args descriptor must still run; the recorder guards the versions of these slots.
    (objects::descr::native_def(init).is_some_and(|def| def.name == "__init__")
        && Gc::<objects::descr::NativeFunction>::downcast(init).and_then(|f| f.owner()) == Some(error)
        && mro::lookup_cached(rt, class, args) == mro::lookup_cached(rt, base, args))
        .then_some(class)
}

/// Read the limit once without invoking an accessor. A trace declines any other
/// representation before constructing the error, so replay cannot duplicate a getter.
/// The number is remembered with the version of `Error`, which any store to the class
/// changes.
fn plain_stack_limit(rt: &mut Rt) -> PyResult<Option<usize>> {
    let Some(error) = type_rt(rt, &JS_ERROR_TYPE) else {
        return Ok(None);
    };
    let version = error.version.get();
    let (read_at, limit) = super::vm_of(rt).interpreter().js_stack_limit.get();
    if version != 0 && read_at == version {
        return Ok(Some(limit));
    }
    let key = Gc::<Str>::exact(name(rt, "stackTraceLimit")?).expect("interned name");
    let limit = dict::get_str(type_namespace(error), key).and_then(number_of).map(|n| n.max(0.0) as usize);
    if let Some(limit) = limit
        && version != 0
    {
        super::vm_of(rt).interpreter().js_stack_limit.set((version, limit));
    }
    Ok(limit)
}

/// Whether [`trace_error_constructor`] accepts `class`, remembered by the class's version
/// (its slots and those of its bases decide): an interpreted `new` asks at every
/// construction.
fn plain_error_class(rt: &mut Rt, class: Gc<Type>) -> bool {
    let version = class.version.get();
    let seen = &super::vm_of(rt).interpreter().js_error_classes;
    if version != 0
        && let Some((_, accepted)) = seen.iter().map(|seen| seen.get()).find(|&(seen, _)| seen == version)
    {
        return accepted;
    }
    let accepted = trace_error_constructor(rt, class.value(rt)).is_some();
    if version != 0 {
        let seen = &super::vm_of(rt).interpreter().js_error_classes;
        // A version never comes back: an entry of a changed class is only ever replaced.
        let slot = seen.iter().position(|seen| seen.get().0 == 0).unwrap_or(version as usize % seen.len());
        seen[slot].set((version, accepted));
    }
    accepted
}

/// The frames tuple of the last error [`trace_new_error`] built; see [`captured_frames`].
static LAST_STACK: super::StateKey = super::StateKey::new("js.Error.lastStack");

/// The tuple an error keeps under [`STACK_SLOT`] for `frames`: the last one captured
/// again when `frames` repeats it, as the errors of a loop do. A tuple is immutable and no
/// JS code can reach this one, so errors may share it.
fn captured_frames(rt: &mut Rt, frames: &[Value]) -> PyResult<Value> {
    let last = state_rt(rt, &LAST_STACK);
    if Gc::<Tuple>::exact(last).is_some_and(|last| tuple::as_slice(&last) == frames) {
        return Ok(last);
    }
    let captured = tuple::from_slice(rt, frames)?;
    super::vm_of(rt).set_state(&LAST_STACK, captured);
    Ok(captured)
}

/// Whether a trace may leave out the `new` of `class` (accepted by
/// [`trace_error_constructor`]) when nothing reads the instance, as the recorder's elided
/// throws do (jit.md §11): building it would run no code, because the class has no
/// finalizer and `Error.stackTraceLimit` is the plain number [`trace_new_error`] reads.
/// Any store to either class changes the version the recorder guards.
///
/// # Errors
/// `MemoryError` when the property name cannot be interned.
pub fn trace_error_droppable(rt: &mut Rt, class: Gc<Type>) -> PyResult<bool> {
    Ok(!class.has_flags(TypeFlags::HAS_FINALIZER) && plain_stack_limit(rt)?.is_some())
}

/// A message whose JS string conversion cannot call user code.
pub fn trace_error_message(message: Value) -> bool {
    message.is_int() || message.is_float() || message.is_bool() || message.is_none()
        || message.is_undefined() || Gc::<Str>::exact(message).is_some()
}

/// Trace leaf for `new Error(message?)`. An object message can invoke JS during coercion:
/// decline it before allocation. `inline` holds only virtual frames, innermost first;
/// the publishing helper snapshot supplies the physical caller and the rest of its stack.
///
/// # Safety
/// `class` was accepted by [`trace_error_constructor`], with its identity and class
/// and metaclass versions still guarded. Its allocator has the builtin exception layout.
pub unsafe fn trace_new_error(rt: &mut Rt, class: Gc<Type>, message: Value, inline: Value) -> PyResult<Value> {
    if rt.heap().alloc_observed() || !trace_error_message(message) {
        return Ok(Value::MISSING);
    }
    let Some(limit) = plain_stack_limit(rt)? else { return Ok(Value::MISSING) };
    let inline = Gc::<Tuple>::exact(inline).expect("recorded virtual frame locations");
    abi::rooted(rt, 3, |rt, roots| {
        let has_message = !message.is_undefined();
        let text = if has_message { js_to_string(rt, message)? } else { rt.shared().consts.empty_str };
        roots.set(0, text);
        // The initializer would replace the allocator's args by exactly this tuple.
        let instance = objects::exceptions::construct_allocating(rt, class, &[text])?;
        roots.set(1, instance);
        let frames = with_stack_snapshot_limit(rt, limit, Value::UNDEFINED, tuple::as_slice(&inline), captured_frames)?;
        roots.set(2, frames);
        fill_fresh_error(rt, instance, has_message.then_some(text), frames)?;
        Ok(instance)
    })
}

/// Gives `instance`, an error without an instance dict yet, the own properties `Error`'s
/// initializer gives it: `message` (`text`, when given; non-enumerable) and the captured
/// `frames` under the stack slot, built from the prepared key layout. The caller roots all
/// three.
fn fill_fresh_error(rt: &mut Rt, instance: Value, text: Option<Value>, frames: Value) -> PyResult<()> {
    let Some(text) = text else {
        // No own `message` or descriptor metadata for new Error(undefined).
        let storage = attrs::instance_dict(rt, instance)?.expect("Error has an instance dict");
        let captured = state_rt(rt, &STACK_SLOT);
        return dict::setitem(rt, storage, captured, frames);
    };
    abi::rooted(rt, 2, |rt, roots| {
        let keys = dict::frozen_storage(state_rt(rt, &ERROR_OWN_KEYS)).expect("Error key table");
        // The dense immutable table from init_error_layouts: entry 0 is message, entry 1
        // the captured stack.
        let own = dict::copy_with_values(rt, keys, &[text, frames])?;
        roots.set(0, own);
        let storage = Gc::<Dict>::exact(own).expect("fresh dict");
        let template = Gc::<dict::FrozenDict>::downcast(state_rt(rt, &ERROR_MESSAGE_FLAGS))
            .expect("Error descriptor template");
        let flags = int_value(i64::from(properties::CONFIGURABLE | properties::WRITABLE));
        let data = dict::from_literal_template(rt, template, &[flags])?;
        roots.set(1, data);
        let data = Gc::<Dict>::exact(data).expect("fresh dict");
        dict::set_metadata(rt, storage, data)?;
        let field = u32::from(rt.type_of(instance).layout().dict_field);
        objects::instance::set_field(rt, instance, field, own);
        Ok(())
    })
}

/// Whether `class`'s `args` is `BaseException`'s, remembered by the class's version (which
/// a change of the class or of a base replaces): `super(message)` asks at every
/// construction.
fn inherits_plain_args(rt: &Rt, class: Gc<Type>) -> bool {
    let version = class.version.get();
    // SAFETY: every runtime handed to the JS helpers is the `rt` of a live `VmThread`.
    let seen = &unsafe { crate::VmThread::from_rt_ref(rt) }.interpreter().js_plain_args;
    if version != 0 && seen.iter().any(|seen| seen.get() == version) {
        return true;
    }
    let args_key = Gc::<Str>::exact(rt.name(objects::Name::Args)).expect("interned name");
    let base = rt.ty(BuiltinType::BaseException);
    if mro::lookup_cached(rt, class, args_key) != mro::lookup_cached(rt, base, args_key) {
        return false;
    }
    if version != 0 {
        seen[version as usize % seen.len()].set(version);
    }
    true
}

/// [`init_error`] of a fresh instance, as `super(message)` in a class extending `Error`
/// meets it: no instance dict yet, an `args` that is `BaseException`'s, a message whose
/// conversion runs no code, no options object and a plain `Error.stackTraceLimit`. The
/// instance then gets what [`trace_new_error`] gives a new `Error`. `false`, nothing done,
/// leaves the initialization to the general path.
fn init_fresh_error(rt: &mut Rt, this: Value, args: &[Value], inline: &[Value]) -> PyResult<bool> {
    let message = arg(args, 0);
    if !this.is_obj() || Gc::<Dict>::downcast(arg(args, 1)).is_some() || !trace_error_message(message) {
        return Ok(false);
    }
    let class = rt.type_of(this);
    let layout = class.layout();
    if layout.kind != Some(abi::ObjKind::Exception) || !layout.has_dict() || attrs::existing_dict(rt, this).is_some() {
        return Ok(false);
    }
    if !inherits_plain_args(rt, class) {
        return Ok(false);
    }
    let Some(limit) = plain_stack_limit(rt)? else { return Ok(false) };
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, this);
        let has_message = !message.is_undefined();
        let text = if has_message { js_to_string(rt, message)? } else { rt.shared().consts.empty_str };
        roots.set(1, text);
        objects::exceptions::store_args(rt, this, &[text])?;
        let frames = with_stack_snapshot_limit(rt, limit, Value::UNDEFINED, inline, captured_frames)?;
        roots.set(2, frames);
        fill_fresh_error(rt, this, has_message.then_some(text), frames)?;
        Ok(true)
    })
}

/// Whether `callee` is `Error`'s native initializer, which `super(message)` of a class
/// extending `Error` calls.
pub fn is_error_init(rt: &Rt, callee: Value) -> bool {
    objects::descr::native_def(callee).is_some_and(|def| def.name == "__init__")
        && Gc::<objects::descr::NativeFunction>::downcast(callee).and_then(|f| f.owner()) == type_rt(rt, &JS_ERROR_TYPE)
}

/// Trace leaf for `super(message?)` reaching `Error`'s initializer ([`is_error_init`]).
///
/// On a fresh instance `this` of a class extending `Error` it does what
/// [`init_fresh_error`] does, with `inline` (the recorded virtual frames, innermost first)
/// before the physical frames of its stack. `MISSING`, nothing done, for every case that
/// function declines and under an allocation observer.
///
/// # Errors
/// Allocation failures.
pub fn trace_init_error(rt: &mut Rt, this: Value, message: Value, inline: Value) -> PyResult<Value> {
    if rt.heap().alloc_observed() {
        return Ok(Value::MISSING);
    }
    let inline = Gc::<Tuple>::exact(inline).expect("recorded virtual frame locations");
    Ok(if init_fresh_error(rt, this, &[message], tuple::as_slice(&inline))? { Value::NONE } else { Value::MISSING })
}

/// Whether a store of `key` into `object` may take [`trace_add_error_property`]: an
/// instance of a class extending `Error` without own `key` now, and a string key that names
/// no stack property.
pub fn error_store_candidate(rt: &Rt, object: Value, key: Value) -> bool {
    object.is_obj()
        && Gc::<Str>::exact(key).is_some()
        && !is_stack_key(key)
        && rt.has_type_flags(object, TypeFlags::BASE_EXC_SUBCLASS)
        && rt.type_of(object).js_native_expando.get()
        && attrs::existing_dict(rt, object).is_some_and(|storage| dict::lookup_fast(rt, storage, key) == Some(None))
}

/// Trace leaf for `error.key = value` ([`add_error_property`]): `None` once stored,
/// `MISSING`, nothing stored, when that path declines.
///
/// # Errors
/// Allocation failures.
pub fn trace_add_error_property(rt: &mut Rt, object: Value, key: Value, value: Value) -> PyResult<Value> {
    if rt.heap().alloc_observed() {
        return Ok(Value::MISSING);
    }
    Ok(if add_error_property(rt, object, key, value)? { Value::NONE } else { Value::MISSING })
}

/// Proven chains of [`add_error_property`]: a list of at most [`STORE_PROOFS`] tuples
/// `(key, class version, dict, keys version, dict, keys version, …)`, each saying that a
/// store of `key` into an instance of the class with that version, lacking own `key`, adds
/// a plain own data property while those dicts on its prototype chain keep their keys
/// versions. The proofs keep the key and the dicts alive; nothing else writes them.
static ERROR_STORE_PROOFS: super::StateKey = super::StateKey::new("js.Error.storeProofs");
/// The most proofs [`ERROR_STORE_PROOFS`] keeps.
const STORE_PROOFS: usize = 8;
/// The longest proof: the key, the class version and up to four dicts with their keys
/// versions; a chain through more dicts is left to the general path.
const PROOF_LEN: usize = 10;

/// `error.key = value` (`OrdinarySet`) adding a plain own property to an error.
///
/// On an instance of a class extending `Error` without own `key`, when its prototype chain
/// lacks `key` or holds it as a writable data property, `CreateDataProperty` appends an own
/// enumerable, writable, configurable data property.
/// `false`, nothing done, leaves the store to the general path: another receiver or key, an
/// own (or virtual stack) property, a non-extensible error, or a chain with an accessor, a
/// read-only `key`, a proxy or another exotic object on it.
///
/// # Errors
/// Allocation failures; a chain walk's errors (only on the first store of a key).
pub(super) fn add_error_property(rt: &mut Rt, object: Value, key: Value, value: Value) -> PyResult<bool> {
    if !object.is_obj() || !rt.has_type_flags(object, TypeFlags::BASE_EXC_SUBCLASS) {
        return Ok(false);
    }
    let class = rt.type_of(object);
    if !class.js_native_expando.get()
        || class.version.get() == 0
        || class.ty() != rt.ty(BuiltinType::Type)
        || Gc::<Str>::exact(key).is_none()
        || is_stack_key(key)
    {
        return Ok(false);
    }
    let Some(storage) = attrs::existing_dict(rt, object) else { return Ok(false) };
    if Gc::<Dict>::exact(storage.value(rt)).is_none() {
        return Ok(false);
    }
    // The descriptor table a fresh error's `message` got from its template holds nothing
    // else: the error is extensible, a new key takes the default attributes and no stale
    // attributes of `key` exist.
    let metadata = dict::metadata(storage);
    let template_metadata = metadata.is_none_or(|data| {
        let shape = data.shape.get();
        shape != 0 && int_value(i64::from(shape)) == state_rt(rt, &ERROR_MESSAGE_SHAPE)
    });
    // Under such a table an own `key` other than a described `message` is a writable data
    // property, which the store overwrites as `OrdinarySet` does: only `message` (or any
    // key under other metadata) must be absent for the store to proceed.
    let plain_own = template_metadata
        && (metadata.is_none() || Gc::<Str>::exact(key).is_some_and(|text| !super::str_is(text, "message")));
    if !plain_own && has_own_key(rt, storage, key)? {
        return Ok(false);
    }
    if !template_metadata && !properties::extensible(rt, storage) || !store_proven(rt, object, class, key)? {
        return Ok(false);
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        if template_metadata {
            properties::store_js(rt, storage, key, value)?;
        } else {
            properties::save(rt, storage, key, properties::Property::data(value, true, true, true))?;
        }
        Ok(true)
    })
}

/// Whether the error storage `storage` has the string key `key`.
fn has_own_key(rt: &mut Rt, storage: Gc<Dict>, key: Value) -> PyResult<bool> {
    match dict::find_fast(rt, storage, key) {
        Some(found) => Ok(found.is_some()),
        None => Ok(dict::lookup(rt, storage, key)?.is_some()),
    }
}

/// Whether [`ERROR_STORE_PROOFS`] holds, or a walk of the chain now proves, that storing
/// `key` into `object` (an instance of `class` without own `key`) adds a plain property.
fn store_proven(rt: &mut Rt, object: Value, class: Gc<Type>, key: Value) -> PyResult<bool> {
    let version = int_value(i64::from(class.version.get()));
    let proofs = Gc::<List>::exact(state_rt(rt, &ERROR_STORE_PROOFS));
    if let Some(proofs) = proofs {
        for index in 0..list::len(proofs) {
            let Some(proof) = list::item_at(proofs, index).and_then(Gc::<Tuple>::exact) else { continue };
            let [stored, stored_version, guards @ ..] = tuple::as_slice(&proof) else { continue };
            if *stored != key || *stored_version != version {
                continue;
            }
            let held = guards.as_chunks::<2>().0.iter().all(|&[link, keys]| {
                Gc::<Dict>::exact(link).is_some_and(|map| int_value(i64::from(dict::keys_version(rt, map))) == keys)
            });
            if held {
                return Ok(true);
            }
        }
    }
    let Some(proof) = store_proof(rt, object, class, key, version)? else { return Ok(false) };
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, proof);
        let proofs = if let Some(proofs) = Gc::<List>::exact(state_rt(rt, &ERROR_STORE_PROOFS)) {
            proofs
        } else {
            let created = list::with_capacity(rt, STORE_PROOFS)?;
            let value = created.value(rt);
            super::vm_of(rt).set_state(&ERROR_STORE_PROOFS, value);
            created
        };
        if list::len(proofs) < STORE_PROOFS {
            list::append(rt, proofs, roots[0])?;
        } else {
            let slot = class.version.get() as usize % STORE_PROOFS;
            // SAFETY: `slot` is below the list's length, checked just above.
            unsafe { list::set_item_unchecked(rt, proofs, slot, roots[0]) };
        }
        Ok(true)
    })
}

/// Walks the prototype chain of `object` (an instance of `class`, at `version`) for `key`
/// as `OrdinarySet` does: the proof tuple of [`ERROR_STORE_PROOFS`] when the walk ends
/// without `key` or at a writable data `key`, passing only class prototype views of
/// `class`'s bases (which `class`'s version pins) and exact dicts with a keys version.
fn store_proof(rt: &mut Rt, object: Value, class: Gc<Type>, key: Value, version: Value) -> PyResult<Option<Value>> {
    if super::native_props::inherited_host_member(rt, object, key) {
        return Ok(None);
    }
    abi::rooted(rt, PROOF_LEN + 1, |rt, roots| {
        roots.set(0, key);
        roots.set(1, version);
        roots.set(PROOF_LEN, object);
        let mut len = 2;
        let mut link = proxy::get_prototype_of(rt, object)?;
        for _ in 0..super::ops_helpers::MAX_CHAIN {
            if !super::is_js_object(link) {
                return tuple::from_slice(rt, &roots[..len]).map(Some);
            }
            if let Some(owner) = super::class_prototype::view_owner(link) {
                if !mro::is_subtype(class, owner) {
                    return Ok(None);
                }
            } else if let Some(map) = Gc::<Dict>::exact(link) {
                let keys = dict::keys_version(rt, map);
                if keys == 0 || len == PROOF_LEN {
                    return Ok(None);
                }
                roots.set(len, link);
                roots.set(len + 1, int_value(i64::from(keys)));
                len += 2;
            } else {
                return Ok(None);
            }
            if let Some(property) = properties::reflect_own(rt, link, key)? {
                if property.accessor() || !property.writable() {
                    return Ok(None);
                }
                return tuple::from_slice(rt, &roots[..len]).map(Some);
            }
            link = proxy::get_prototype_of(rt, link)?;
        }
        Ok(None)
    })
}

/// `new class(message?)` outside a trace, for an exact Error class and a message whose
/// conversion runs no code: the instance [`trace_new_error`] builds from the prepared key
/// layout. The interpreter's `new` asks here before anything else for an exception class
/// (`ops::calls`), and `js_new` for every other caller. `None` leaves the construction to
/// the class's `__new__` and `__init__`: another class, an options argument, an object
/// message, an allocation observer, or a stack limit that is not a plain number.
pub(crate) fn new_plain_error(rt: &mut Rt, class: Gc<Type>, args: &[Value]) -> PyResult<Option<Value>> {
    let message = arg(args, 0);
    if args.len() > 1
        || !class.has_flags(TypeFlags::BASE_EXC_SUBCLASS)
        || !trace_error_message(message)
        || !plain_error_class(rt, class)
    {
        return Ok(None);
    }
    let inline = rt.shared().consts.empty_tuple;
    // SAFETY: `trace_error_constructor` accepted the class at its current version.
    let error = unsafe { trace_new_error(rt, class, message, inline) }?;
    Ok((!error.is_missing()).then_some(error))
}

/// The `message` of an error, or `str(exc)` for Python exceptions.
fn error_message(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let key = name(rt, "message")?;
    match attribute::getattr_opt(rt, this, key)? {
        Some(message) if message.is_str() => Ok(message),
        _ => {
            let key = name(rt, "args")?;
            if let Some(args) = attribute::getattr_opt(rt, this, key)?
                && let Some(args) = Gc::<Tuple>::downcast(args)
                && tuple::len(args) == 1
            {
                return js_to_string(rt, tuple::item(args, 0));
            }
            let base = rt.ty(BuiltinType::BaseException);
            let str_method = mro::lookup_name(rt, base, objects::Name::Str);
            match str_method {
                Some(method) => call::call_with_self(rt, method, this, &[], Value::NONE),
                None => new_str(rt, ""),
            }
        }
    }
}

/// `Error.prototype.toString`: `"name: message"` (or just one when the other is empty).
pub fn error_text(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // The JS `name`, own or inherited from the class's prototype (`Error.prototype.toString`).
    let key = name(rt, "name")?;
    let error_name = match get_prop(rt, this, key)? {
        n if n.is_undefined() => "Error".to_owned(),
        n if n.is_str() => to_text(rt, n)?,
        n => {
            let text = js_to_string(rt, n)?;
            to_text(rt, text)?
        }
    };
    let message = error_message(rt, this)?;
    let message = to_text(rt, message)?;
    let mut text = error_name;
    if !message.is_empty() {
        if !text.is_empty() {
            text.push_str(": ");
        }
        text.push_str(&message);
    }
    new_str(rt, &text)
}
