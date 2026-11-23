//! JS `Map`, `Set` and a minimal `RegExp` (backed by Python's `re`).
//!
//! `Map` and `Set` are static classes whose instances keep an insertion-ordered dict in
//! trailing field 0 (`Set` maps each member to itself); `__iter__` makes `for…of` and spread
//! work through the ordinary iterator protocol. `RegExp` keeps its source, flags and the
//! compiled Python pattern in fields 0–2.

use std::fmt::Write as _;

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::typeobj::Type;
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attribute, attrs, call,
    container, descr, instance, typeops,
};

use super::ops_helpers::{get_elem, lookup_array_index, to_text};
use super::{
    JS_MAP_TYPE, JS_REGEXP_TYPE, JS_SET_TYPE, arg, call_this, int_value, is_callable,
    is_js_instance, js_to_string, name, new_str, registered, rust_text, syntax_error, type_error,
    type_rt,
};
use crate::state::VmThread;

/// The storage field of `Map`/`Set`.
const STORAGE: u32 = 0;
/// `RegExp` fields.
const SOURCE: u32 = 0;
/// `RegExp` flags field.
const FLAGS: u32 = 1;
/// `RegExp` compiled pattern field.
const PATTERN: u32 = 2;

/// Creates `Map`, `Set` and `RegExp`.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    for (key, name, fields, methods) in [
        (&JS_MAP_TYPE, "Map", 1, MAP_METHODS),
        (&JS_SET_TYPE, "Set", 1, SET_METHODS),
        (&JS_REGEXP_TYPE, "RegExp", 3, REGEXP_METHODS),
    ] {
        let base = vm.rt.ty(BuiltinType::Object);
        let mut layout = base.layout();
        layout.fields += fields;
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name,
                module: "js",
                doc: None,
                layout,
                flags: TypeFlags::BASE_TYPE,
                methods,
            },
            &[base],
        )?;
        vm.register_type(key, ty);
    }
    Ok(())
}

/// The storage dict of a `Map`/`Set`, created on first use.
#[inline]
fn storage(rt: &mut Rt, this: Value) -> PyResult<Gc<Dict>> {
    match Gc::<Dict>::exact(instance::field(rt, this, STORAGE)) {
        Some(existing) => Ok(existing),
        None => new_storage(rt, this),
    }
}

#[cold]
fn new_storage(rt: &mut Rt, this: Value) -> PyResult<Gc<Dict>> {
    let fresh = dict::new(rt)?;
    instance::set_field(rt, this, STORAGE, fresh);
    Ok(Gc::<Dict>::exact(fresh).expect("fresh dict"))
}

/// Returns the original method descriptor and lets the caller pass its receiver directly.
/// Other classes, instance shadows and non-method attributes use normal attribute access.
pub(super) fn load_method(rt: &mut Rt, this: Value, key: Value) -> PyResult<Option<Value>> {
    if !this.is_obj() {
        return Ok(None);
    }
    let ty = rt.type_of(this);
    if Some(ty) != type_rt(rt, &JS_MAP_TYPE) && Some(ty) != type_rt(rt, &JS_SET_TYPE) {
        return Ok(None);
    }
    if let attrs::MethodPlan::Method { function, .. } = attrs::probe_method(rt, this, key)?
        && let Some(descr::NativeEntry::Unbound { owner, .. }) = descr::native_entry(function)
        && owner == ty
    {
        return Ok(Some(function));
    }
    Ok(None)
}

/// A `Map`/`Set` key: integral floats fold into ints so `1` and `1.0` meet; `NaN` keeps its
/// single canonical bit pattern.
fn key_of(value: Value) -> Value {
    if value.is_float() {
        let n = value.as_f64();
        return super::number_value(if n == 0.0 { 0.0 } else { n });
    }
    value
}

/// A variadic RegExp method taking `self` plus any arguments.
const fn method(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// Iterates an iterable, feeding each item to `each`.
fn for_each_item(rt: &mut Rt, iterable: Value, mut each: impl FnMut(&mut Rt, Value) -> PyResult<()>) -> PyResult<()> {
    if iterable.is_none() || iterable.is_undefined() {
        return Ok(());
    }
    let method = super::control::iterator_property(rt, iterable)?;
    if method.is_some() || iterable.is_list() || iterable.is_str() {
        return super::control::for_each_value(rt, iterable, method, each);
    }
    let iterator = container::iter(rt, iterable)?;
    while let Some(item) = container::next(rt, iterator)? {
        each(rt, item)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Map.
// ---------------------------------------------------------------------------------------

fn collection_new(rt: &mut Rt, _this: Value, args: &[Value], _kwnames: Value) -> PyResult<Value> {
    let cls = args
        .first()
        .copied()
        .and_then(Gc::<Type>::downcast)
        .ok_or_else(|| type_error(rt, "expected a class as first argument to __new__"))?;
    instance::new(rt, cls)
}

pub(super) static MAP_METHODS: &[MethodDef] = &[
    MethodDef::static_method("__new__", NativeFn::Keywords(collection_new)),
    MethodDef::method("__init__", NativeFn::JsOneArg(map_init)),
    MethodDef::method("get", NativeFn::JsOneArg(map_get)),
    MethodDef::method("set", NativeFn::JsTwoArgs(map_set)),
    MethodDef::method("has", NativeFn::JsOneArg(map_has)),
    MethodDef::method("delete", NativeFn::JsOneArg(map_delete)),
    MethodDef::method("clear", NativeFn::JsNoArgs(map_clear)),
    MethodDef::method("keys", NativeFn::JsNoArgs(map_keys)),
    MethodDef::method("values", NativeFn::JsNoArgs(map_values)),
    MethodDef::method("entries", NativeFn::JsNoArgs(map_entries)),
    MethodDef::method("forEach", NativeFn::JsTwoArgs(map_for_each)),
    MethodDef::method("__iter__", NativeFn::JsNoArgs(map_entries)),
    MethodDef::method("__len__", NativeFn::NoArgs(size)),
    MethodDef::getter("size", size),
];

fn map_init(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    for_each_item(rt, iterable, |rt, entry| {
        if let Some(items) = Gc::<List>::exact(entry) {
            if let (Some(key), Some(value)) = (list::item_at(items, 0), list::item_at(items, 1))
                && !list::has_holes(items)
            {
                return dict::setitem(rt, target, key_of(key), value);
            }
            return abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, lookup_array_index(rt, items, 0)?.unwrap_or(Value::UNDEFINED));
                let value = lookup_array_index(rt, items, 1)?.unwrap_or(Value::UNDEFINED);
                dict::setitem(rt, target, key_of(roots[0]), value)
            });
        }
        let zero = int_value(0);
        let one = int_value(1);
        if Gc::<Dict>::downcast(entry).is_some() {
            return abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, get_elem(rt, entry, zero)?);
                let value = get_elem(rt, entry, one)?;
                dict::setitem(rt, target, key_of(roots[0]), value)
            });
        }
        let key = container::getitem(rt, entry, zero)?;
        let value = container::getitem(rt, entry, one)?;
        dict::setitem(rt, target, key_of(key), value)
    })?;
    Ok(Value::NONE)
}

fn map_get(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    Ok(dict::lookup(rt, target, key_of(key))?.unwrap_or(Value::UNDEFINED))
}

fn map_set(rt: &mut Rt, this: Value, key: Value, value: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    dict::setitem(rt, target, key_of(key), value)?;
    Ok(this)
}

fn map_has(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    Ok(Value::from_bool(dict::contains(rt, target, key_of(key))?))
}

fn map_delete(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    Ok(Value::from_bool(dict::remove(rt, target, key_of(key))?.is_some()))
}

fn map_clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    dict::clear(rt, target);
    Ok(Value::UNDEFINED)
}

/// A list iterator over a snapshot of the entries, projected by `pick`.
fn entries_iter(
    rt: &mut Rt,
    this: Value,
    mut pick: impl FnMut(&mut Rt, Value, Value) -> PyResult<Value>,
) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let out = list::with_capacity(rt, dict::len(target))?;
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(target, &mut cursor) {
        let item = pick(rt, key, value)?;
        list::append(rt, out, item)?;
    }
    list::iter(rt, out)
}

fn map_keys(rt: &mut Rt, this: Value) -> PyResult<Value> {
    entries_iter(rt, this, |_, key, _| Ok(key))
}

fn map_values(rt: &mut Rt, this: Value) -> PyResult<Value> {
    entries_iter(rt, this, |_, _, value| Ok(value))
}

fn map_entries(rt: &mut Rt, this: Value) -> PyResult<Value> {
    entries_iter(rt, this, |rt, key, value| list::from_slice(rt, &[key, value]))
}

fn map_for_each(rt: &mut Rt, this: Value, callback: Value, this_arg: Value) -> PyResult<Value> {
    if !is_callable(rt, callback) {
        return Err(type_error(rt, "Map.prototype.forEach callback is not a function"));
    }
    let target = storage(rt, this)?;
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(target, &mut cursor) {
        call_this(rt, callback, this_arg, &[value, key, this])?;
    }
    Ok(Value::UNDEFINED)
}

fn size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    Ok(int_value(i64::try_from(dict::len(target)).unwrap_or(i64::MAX)))
}

// ---------------------------------------------------------------------------------------
// Set.
// ---------------------------------------------------------------------------------------

pub(super) static SET_METHODS: &[MethodDef] = &[
    MethodDef::static_method("__new__", NativeFn::Keywords(collection_new)),
    MethodDef::method("__init__", NativeFn::JsOneArg(set_init)),
    MethodDef::method("add", NativeFn::JsOneArg(set_add)),
    MethodDef::method("has", NativeFn::JsOneArg(map_has)),
    MethodDef::method("delete", NativeFn::JsOneArg(map_delete)),
    MethodDef::method("clear", NativeFn::JsNoArgs(map_clear)),
    MethodDef::method("keys", NativeFn::JsNoArgs(map_keys)),
    MethodDef::method("values", NativeFn::JsNoArgs(map_keys)),
    MethodDef::method("entries", NativeFn::JsNoArgs(set_entries)),
    MethodDef::method("forEach", NativeFn::JsTwoArgs(set_for_each)),
    MethodDef::method("__iter__", NativeFn::JsNoArgs(map_keys)),
    MethodDef::method("__len__", NativeFn::NoArgs(size)),
    MethodDef::getter("size", size),
];

fn set_init(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    for_each_item(rt, iterable, |rt, item| {
        let key = key_of(item);
        dict::setitem(rt, target, key, key)
    })?;
    Ok(Value::NONE)
}

fn set_add(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let key = key_of(key);
    dict::setdefault(rt, target, key, key)?;
    Ok(this)
}

fn set_entries(rt: &mut Rt, this: Value) -> PyResult<Value> {
    entries_iter(rt, this, |rt, key, _| list::from_slice(rt, &[key, key]))
}

fn set_for_each(rt: &mut Rt, this: Value, callback: Value, this_arg: Value) -> PyResult<Value> {
    if !is_callable(rt, callback) {
        return Err(type_error(rt, "Set.prototype.forEach callback is not a function"));
    }
    let target = storage(rt, this)?;
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(target, &mut cursor) {
        call_this(rt, callback, this_arg, &[key, key, this])?;
    }
    Ok(Value::UNDEFINED)
}

/// Whether `value` is a JS `Map`.
pub fn is_map(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_MAP_TYPE)
}

/// Whether `value` is a JS `Set`.
pub fn is_set(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_SET_TYPE)
}

/// The storage dict of a `Map`/`Set` (for `console.log` and `JSON`).
pub fn entries_of(rt: &mut Rt, value: Value) -> PyResult<Gc<Dict>> {
    storage(rt, value)
}

// The trace operations share the interpreter's normalization but refuse before
// running Python hash/equality or mutating a collection with an unsupported key.
pub(super) fn trace_storage(rt: &Rt, this: Value, map: bool) -> Option<Gc<Dict>> {
    let key = if map { &JS_MAP_TYPE } else { &JS_SET_TYPE };
    if super::type_rt(rt, key)? != rt.type_of(this) {
        return None;
    }
    // SAFETY: the exact collection type has a trailing storage field.
    Gc::<Dict>::exact(unsafe { instance::field_unchecked(this, STORAGE) })
}

pub(super) fn trace_probe(rt: &Rt, storage: Gc<Dict>, key: Value) -> Option<Option<Value>> {
    dict::lookup_fast(rt, storage, key_of(key))
}

pub(super) fn trace_store(
    rt: &mut Rt,
    storage: Gc<Dict>,
    key: Value,
    value: Option<Value>,
) -> Option<PyResult<()>> {
    let key = key_of(key);
    match value {
        Some(value) => dict::set_fast(rt, storage, key, value),
        None => dict::setdefault_fast(rt, storage, key, key).map(|result| result.map(drop)),
    }
}

pub(super) fn trace_delete(rt: &mut Rt, storage: Gc<Dict>, key: Value) -> Option<bool> {
    dict::remove_fast(rt, storage, key_of(key))
}

// ---------------------------------------------------------------------------------------
// RegExp.
// ---------------------------------------------------------------------------------------

static REGEXP_METHODS: &[MethodDef] = &[
    MethodDef::static_method("__new__", NativeFn::Keywords(collection_new)),
    method("__init__", regexp_init),
    method("test", regexp_test),
    method("exec", regexp_exec),
    MethodDef::method("toString", NativeFn::NoArgs(regexp_to_string)),
    MethodDef::method("__str__", NativeFn::NoArgs(regexp_to_string)),
    MethodDef::getter("source", regexp_source),
    MethodDef::getter("flags", regexp_flags),
    MethodDef::getter("global", regexp_global),
    MethodDef::getter("ignoreCase", regexp_ignore_case),
    MethodDef::getter("multiline", regexp_multiline),
];

/// Translates JS pattern syntax to Python's: named groups `(?<n>` → `(?P<n>`, `\k<n>` →
/// `(?P=n)`, `\d`-style escapes pass through, `\/` → `/`, `$` stays an anchor.
fn translate_pattern(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len() + 8);
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '\\' && index + 1 < chars.len() {
            let next = chars[index + 1];
            if next == '/' {
                out.push('/');
                index += 2;
                continue;
            }
            if next == 'k' && chars.get(index + 2) == Some(&'<') {
                let close = chars[index + 3..].iter().position(|&c| c == '>');
                if let Some(close) = close {
                    let group: String = chars[index + 3..index + 3 + close].iter().collect();
                    let _ = write!(out, "(?P={group})");
                    index += 4 + close;
                    continue;
                }
            }
            out.push(c);
            out.push(next);
            index += 2;
            continue;
        }
        if c == '(' && chars.get(index + 1) == Some(&'?') && chars.get(index + 2) == Some(&'<')
            && !matches!(chars.get(index + 3), Some('=' | '!'))
        {
            out.push_str("(?P<");
            index += 3;
            continue;
        }
        out.push(c);
        index += 1;
    }
    out
}

/// Python `re` flags for JS flags.
fn python_flags(flags: &str) -> i64 {
    let mut bits = 0;
    for flag in flags.chars() {
        bits |= match flag {
            'i' => 2,
            'm' => 8,
            's' => 16,
            _ => 0,
        };
    }
    bits
}

/// The `re` module.
fn re_module(rt: &mut Rt) -> PyResult<Value> {
    let module = new_str(rt, "re")?;
    crate::import::import_module(super::vm_of(rt), module)
}

fn regexp_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let pattern = arg(args, 0);
    let (source, mut flags) = if is_regexp(rt, pattern) {
        (instance::field(rt, pattern, SOURCE), instance::field(rt, pattern, FLAGS))
    } else {
        let source = if pattern.is_undefined() { new_str(rt, "(?:)")? } else { js_to_string(rt, pattern)? };
        (source, Value::UNDEFINED)
    };
    if !arg(args, 1).is_undefined() || flags.is_unbound() || flags.is_undefined() {
        flags = if arg(args, 1).is_undefined() { new_str(rt, "")? } else { js_to_string(rt, args[1])? };
    }
    let flags_text = to_text(rt, flags)?;
    if let Some(bad) = flags_text.chars().find(|c| !"dgimsuyv".contains(*c)) {
        return Err(syntax_error(rt, format_args!("Invalid regular expression flags '{bad}'")));
    }
    let translated = translate_pattern(&to_text(rt, source)?);
    let re = re_module(rt)?;
    let compile_name = name(rt, "compile")?;
    let compile = attribute::getattr(rt, re, compile_name)?;
    let translated = new_str(rt, &translated)?;
    let bits = int_value(python_flags(&flags_text));
    let Ok(compiled) = call::call(rt, compile, &[translated, bits], Value::NONE) else {
        rt.clear_exception();
        let shown = to_text(rt, source)?;
        return Err(syntax_error(
            rt,
            format_args!("Invalid regular expression: /{shown}/"),
        ));
    };
    instance::set_field(rt, this, SOURCE, source);
    instance::set_field(rt, this, FLAGS, flags);
    instance::set_field(rt, this, PATTERN, compiled);
    Ok(Value::NONE)
}

/// Whether `value` is a JS `RegExp`.
pub fn is_regexp(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_REGEXP_TYPE)
}

/// Whether a `RegExp` has flag `flag`.
fn has_flag(rt: &Rt, re: Value, flag: char) -> bool {
    Gc::<Str>::exact(instance::field(rt, re, FLAGS)).is_some_and(|f| rust_text(f).contains(flag))
}

/// Calls `pattern.<method>(*args)` on a `RegExp`'s compiled pattern.
fn pattern_call(rt: &mut Rt, re: Value, method: &'static str, args: &[Value]) -> PyResult<Value> {
    let pattern = instance::field(rt, re, PATTERN);
    let key = name(rt, method)?;
    let bound = attribute::getattr(rt, pattern, key)?;
    call::call(rt, bound, args, Value::NONE)
}

/// A `RegExp` from any pattern argument (`str.match("a+")` compiles the string).
fn coerce_regexp(rt: &mut Rt, value: Value, flags: &str) -> PyResult<Value> {
    if is_regexp(rt, value) {
        return Ok(value);
    }
    let ty = registered(rt, &JS_REGEXP_TYPE)?;
    let class = ty.value(rt);
    let source = if value.is_undefined() { new_str(rt, "(?:)")? } else { js_to_string(rt, value)? };
    let flags = new_str(rt, flags)?;
    call::call(rt, class, &[source, flags], Value::NONE)
}

/// A JS match array from a Python match object: `[whole, ...groups]` with `undefined` for
/// groups that did not take part.
fn match_array(rt: &mut Rt, matched: Value) -> PyResult<Value> {
    let key = name(rt, "groups")?;
    let groups_method = attribute::getattr(rt, matched, key)?;
    let groups = call::call(rt, groups_method, &[], Value::NONE)?;
    let key = name(rt, "group")?;
    let group = attribute::getattr(rt, matched, key)?;
    let zero = int_value(0);
    let whole = call::call(rt, group, &[zero], Value::NONE)?;
    let out = list::with_capacity(rt, 1)?;
    list::append(rt, out, whole)?;
    for_each_item(rt, groups, |rt, item| list::append(rt, out, if item.is_none() { Value::UNDEFINED } else { item }))?;
    Ok(out.value(rt))
}

fn regexp_test(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let subject = js_to_string(rt, arg(args, 0))?;
    let found = pattern_call(rt, this, "search", &[subject])?;
    Ok(Value::from_bool(!found.is_none()))
}

fn regexp_exec(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let subject = js_to_string(rt, arg(args, 0))?;
    let found = pattern_call(rt, this, "search", &[subject])?;
    if found.is_none() {
        return Ok(Value::NONE);
    }
    match_array(rt, found)
}

fn regexp_to_string(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = to_text(rt, instance::field(rt, this, SOURCE))?;
    let flags = to_text(rt, instance::field(rt, this, FLAGS))?;
    new_str(rt, &format!("/{source}/{flags}"))
}

fn regexp_source(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(instance::field(rt, this, SOURCE))
}

fn regexp_flags(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(instance::field(rt, this, FLAGS))
}

fn regexp_global(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(has_flag(rt, this, 'g')))
}

fn regexp_ignore_case(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(has_flag(rt, this, 'i')))
}

fn regexp_multiline(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(has_flag(rt, this, 'm')))
}

/// Translates a JS replacement template to a Python one: `$&` → `\g<0>`, `$n` → `\g<n>`,
/// `$<name>` → `\g<name>`, `$$` → `$`, and backslashes escaped.
fn translate_template(template: &str) -> String {
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::with_capacity(template.len());
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '\\' {
            out.push_str("\\\\");
            index += 1;
            continue;
        }
        if c == '$' && index + 1 < chars.len() {
            let next = chars[index + 1];
            if next == '$' {
                out.push('$');
                index += 2;
                continue;
            }
            if next == '&' {
                out.push_str("\\g<0>");
                index += 2;
                continue;
            }
            if next.is_ascii_digit() {
                let mut end = index + 1;
                while end < chars.len() && chars[end].is_ascii_digit() && end < index + 3 {
                    end += 1;
                }
                let digits: String = chars[index + 1..end].iter().collect();
                let _ = write!(out, "\\g<{digits}>");
                index = end;
                continue;
            }
            if next == '<'
                && let Some(close) = chars[index + 2..].iter().position(|&c| c == '>')
            {
                let group: String = chars[index + 2..index + 2 + close].iter().collect();
                let _ = write!(out, "\\g<{group}>");
                index += 3 + close;
                continue;
            }
        }
        out.push(c);
        index += 1;
    }
    out
}

/// Calls a JS replacer function from Python's `re.sub`: `(match, ...groups, offset, input)`.
static REPLACER: MethodDef = MethodDef::method("replacer", NativeFn::OneArg(replacer_call));

fn replacer_call(rt: &mut Rt, state: Value, matched: Value) -> PyResult<Value> {
    let state = Gc::<objects::tuple::Tuple>::downcast(state).expect("replacer state tuple");
    let saved = objects::tuple::as_slice(&state);
    let (callback, subject) = (saved[0], saved[1]);
    let parts = match_array(rt, matched)?;
    let parts = Gc::<List>::exact(parts).expect("match array");
    let key = name(rt, "start")?;
    let start_method = attribute::getattr(rt, matched, key)?;
    let start = call::call(rt, start_method, &[], Value::NONE)?;
    // The offset is in code points; convert to UTF-16 units for JS.
    let offset = if let (Some(text), true) = (Gc::<Str>::exact(subject), start.is_int()) {
        let points = usize::try_from(start.as_int()).unwrap_or(0);
        let prefix: usize = objects::string::code_points(text).take(points).map(|cp| if cp > 0xFFFF { 2 } else { 1 }).sum();
        int_value(i64::try_from(prefix).unwrap_or(0))
    } else {
        start
    };
    list::append(rt, parts, offset)?;
    list::append(rt, parts, subject)?;
    let snapshot = super::protos::list_snapshot(rt, parts)?;
    let result = call::call(rt, callback, objects::tuple::as_slice(&snapshot), Value::NONE)?;
    js_to_string(rt, result)
}

/// `subject.replace(re, replacement)` / `replaceAll`.
pub fn regexp_replace(rt: &mut Rt, re: Value, subject: Value, replacement: Value, all: bool) -> PyResult<Value> {
    if all && !has_flag(rt, re, 'g') {
        return Err(type_error(rt, "replaceAll must be called with a global RegExp"));
    }
    let repl = if is_callable(rt, replacement) {
        let state = objects::tuple::from_slice(rt, &[replacement, subject])?;
        descr::new_native_function(rt, &REPLACER, state)?
    } else {
        let template = to_text(rt, replacement)?;
        new_str(rt, &translate_template(&template))?
    };
    let count = int_value(i64::from(!(all || has_flag(rt, re, 'g'))));
    pattern_call(rt, re, "sub", &[repl, subject, count])
}

/// `subject.split(re)`.
pub fn regexp_split(rt: &mut Rt, re: Value, subject: Value) -> PyResult<Value> {
    let parts = pattern_call(rt, re, "split", &[subject])?;
    let out = list::with_capacity(rt, 0)?;
    for_each_item(rt, parts, |rt, item| list::append(rt, out, if item.is_none() { Value::UNDEFINED } else { item }))?;
    Ok(out.value(rt))
}

/// `subject.match(pattern)`: all matches for a global regex, else the first match array.
pub fn regexp_match(rt: &mut Rt, pattern: Value, subject: Value) -> PyResult<Value> {
    let re = coerce_regexp(rt, pattern, "")?;
    if has_flag(rt, re, 'g') {
        let found = pattern_call(rt, re, "finditer", &[subject])?;
        let out = list::with_capacity(rt, 0)?;
        let key = name(rt, "group")?;
        for_each_item(rt, found, |rt, matched| {
            let group = attribute::getattr(rt, matched, key)?;
            let zero = int_value(0);
            let whole = call::call(rt, group, &[zero], Value::NONE)?;
            list::append(rt, out, whole)
        })?;
        return Ok(if list::len(out) == 0 { Value::NONE } else { out.value(rt) });
    }
    let found = pattern_call(rt, re, "search", &[subject])?;
    if found.is_none() {
        return Ok(Value::NONE);
    }
    match_array(rt, found)
}

/// `subject.search(pattern)`: the UTF-16 index of the first match, or -1.
pub fn regexp_search(rt: &mut Rt, pattern: Value, subject: Value) -> PyResult<Value> {
    let re = coerce_regexp(rt, pattern, "")?;
    let found = pattern_call(rt, re, "search", &[subject])?;
    if found.is_none() {
        return Ok(int_value(-1));
    }
    let key = name(rt, "start")?;
    let start_method = attribute::getattr(rt, found, key)?;
    let start = call::call(rt, start_method, &[], Value::NONE)?;
    let points = usize::try_from(start.as_int()).unwrap_or(0);
    let Some(text) = Gc::<Str>::exact(subject) else { return Ok(start) };
    let units = objects::string::code_points(text).take(points).map(|cp| if cp > 0xFFFF { 2 } else { 1 }).sum::<usize>();
    Ok(int_value(i64::try_from(units).unwrap_or(0)))
}

/// The JS `RegExp` class (for the globals).
pub fn regexp_type(rt: &mut Rt) -> PyResult<Gc<Type>> {
    registered(rt, &JS_REGEXP_TYPE)
}
