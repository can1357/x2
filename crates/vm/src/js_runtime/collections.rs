//! JS `Map`, `Set` and a minimal `RegExp` (backed by Python's `re`).
//!
//! `Map` and `Set` are static classes whose instances keep a [`table::Table`] in trailing
//! field 0 (`Set` maps each member to itself): keys meet by SameValueZero without calling
//! Python, and `forEach` and the native `MapIterator`/`SetIterator` follow mutation made
//! while they run. `Symbol.iterator` (the `entries`/`values` descriptor) and `__iter__` make
//! `for…of`, spread and Python iteration work; the iterators are their own `Symbol.iterator`.
//! `RegExp` keeps its source, flags and the compiled Python pattern in fields 0–2.

mod table;

use std::cell::Cell;
use std::fmt::Write as _;

use abi::Value;
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::typeobj::{IterNextFn, Type};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attribute, attrs,
    call, container, descr, instance, typeops,
};

pub use table::Cursor;
use table::{Key, Table};

use super::ops_helpers::{get_elem, lookup_array_index, to_text};
use super::{
    JS_MAP_TYPE, JS_REGEXP_TYPE, JS_SET_TYPE, arg, call_this, int_value, is_callable,
    is_js_instance, js_to_string, name, new_str, put, registered, rust_text, syntax_error,
    type_error, type_rt,
};
use crate::registry::TypeKey;
use crate::state::VmThread;

/// The storage field of `Map`/`Set`.
const STORAGE: u32 = 0;
/// `RegExp` fields.
const SOURCE: u32 = 0;
/// `RegExp` flags field.
const FLAGS: u32 = 1;
/// `RegExp` compiled pattern field.
const PATTERN: u32 = 2;

/// The internal type of a `Map`/`Set`'s table.
static TABLE_TYPE: TypeKey = TypeKey::new("js.CollectionTable");
/// `Map.prototype.entries()` and friends.
static MAP_ITERATOR_TYPE: TypeKey = TypeKey::new("js.MapIterator");
/// `Set.prototype.values()` and friends.
static SET_ITERATOR_TYPE: TypeKey = TypeKey::new("js.SetIterator");

/// Creates `Map`, `Set`, their iterators and `RegExp`.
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
    for (key, name, methods) in [
        (&TABLE_TYPE, "CollectionTable", &[] as &[MethodDef]),
        (&MAP_ITERATOR_TYPE, "MapIterator", ITERATOR_METHODS),
        (&SET_ITERATOR_TYPE, "SetIterator", ITERATOR_METHODS),
    ] {
        let base = vm.rt.ty(BuiltinType::Object);
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name,
                module: "js",
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods,
            },
            &[base],
        )?;
        if !methods.is_empty() {
            ty.iternext.set(Some(iterator_step as IterNextFn));
        }
        vm.register_type(key, ty);
    }
    Ok(())
}

/// Gives `Map`, `Set` and their iterators their symbol-keyed members once the well-known
/// symbols exist. Like the other native classes, each class is its own prototype: its
/// namespace stores `Symbol.toStringTag` and `Symbol.iterator`, the very `entries`
/// (`Map`) or `values` (`Set`) descriptor, and for an iterator its `__iter__` (itself).
///
/// # Errors
/// Raises when a type or method is missing; propagates allocation failures.
pub(super) fn install_symbols(rt: &mut Rt) -> PyResult<()> {
    let iterator_key = super::symbols::iterator(rt, false);
    let tag_key = super::symbols::to_string_tag(rt);
    for (key, tag, iterator) in [(&JS_MAP_TYPE, "Map", "entries"), (&JS_SET_TYPE, "Set", "values")] {
        let namespace = super::type_namespace(registered(rt, key)?);
        let method_name = name(rt, iterator)?;
        let method = dict::lookup(rt, namespace, method_name)?
            .ok_or_else(|| rt.raise(Exc::SystemError, "a collection lost its iterator method"))?;
        dict::setitem(rt, namespace, iterator_key, method)?;
        let tag = new_str(rt, tag)?;
        dict::setitem(rt, namespace, tag_key, tag)?;
    }
    for (key, tag) in [(&MAP_ITERATOR_TYPE, "Map Iterator"), (&SET_ITERATOR_TYPE, "Set Iterator")] {
        let ty = registered(rt, key)?;
        super::iterators::install_iterator_symbols(rt, ty, tag)?;
    }
    Ok(())
}

/// Whether `value` is a native `Map`/`Set` iterator, stepped without its JS `next`.
pub(super) fn is_iterator(rt: &Rt, value: Value) -> bool {
    value.is_obj()
        && [&MAP_ITERATOR_TYPE, &SET_ITERATOR_TYPE]
            .into_iter()
            .any(|key| type_rt(rt, key) == Some(rt.type_of(value)))
}

/// The table of a `Map`/`Set`, created on first use.
#[inline]
fn storage(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if !is_map(rt, this) && !is_set(rt, this) {
        return Err(type_error(rt, "Map/Set method called on an incompatible receiver"));
    }
    let existing = instance::field(rt, this, STORAGE);
    if native::get::<Table>(&existing).is_some() {
        return Ok(existing);
    }
    new_storage(rt, this)
}

#[cold]
fn new_storage(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = registered(rt, &TABLE_TYPE)?;
    let fresh = native::alloc(rt, ty, Table::default())?;
    instance::set_field(rt, this, STORAGE, fresh);
    Ok(fresh)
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
    MethodDef::method("has", NativeFn::JsOneArg(collection_has)),
    MethodDef::method("delete", NativeFn::JsOneArg(collection_delete)),
    MethodDef::method("clear", NativeFn::JsNoArgs(collection_clear)),
    MethodDef::method("keys", NativeFn::JsNoArgs(collection_keys)),
    MethodDef::method("values", NativeFn::JsNoArgs(map_values)),
    MethodDef::method("entries", NativeFn::JsNoArgs(collection_entries)),
    MethodDef::method("forEach", NativeFn::JsTwoArgs(map_for_each)),
    MethodDef::method("__iter__", NativeFn::JsNoArgs(collection_entries)),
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
                return store(rt, target, key, value);
            }
            return abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, lookup_array_index(rt, items, 0)?.unwrap_or(Value::UNDEFINED));
                let value = lookup_array_index(rt, items, 1)?.unwrap_or(Value::UNDEFINED);
                store(rt, target, roots[0], value)
            });
        }
        let zero = int_value(0);
        let one = int_value(1);
        if Gc::<Dict>::downcast(entry).is_some() {
            return abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, get_elem(rt, entry, zero)?);
                let value = get_elem(rt, entry, one)?;
                store(rt, target, roots[0], value)
            });
        }
        let key = container::getitem(rt, entry, zero)?;
        let value = container::getitem(rt, entry, one)?;
        store(rt, target, key, value)
    })?;
    Ok(Value::NONE)
}

/// Sets `key` to `value` in the table `target`.
fn store(rt: &mut Rt, target: Value, key: Value, value: Value) -> PyResult<()> {
    let key = Key::new(rt, key);
    table::of(&target).set(rt, target, key, value)
}

fn map_get(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let key = Key::new(rt, key);
    Ok(table::of(&target).get(key).unwrap_or(Value::UNDEFINED))
}

fn map_set(rt: &mut Rt, this: Value, key: Value, value: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    store(rt, target, key, value)?;
    Ok(this)
}

fn collection_has(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let key = Key::new(rt, key);
    Ok(Value::from_bool(table::of(&target).has(key)))
}

fn collection_delete(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let key = Key::new(rt, key);
    Ok(Value::from_bool(table::of(&target).delete(rt, target, key)))
}

fn collection_clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    table::of(&target).clear(rt, target);
    Ok(Value::UNDEFINED)
}

/// `keys()`, and a `Set`'s `values()` and `__iter__`.
fn collection_keys(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_iterator(rt, this, Pick::Keys)
}

fn map_values(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_iterator(rt, this, Pick::Values)
}

/// `entries()`, and a `Map`'s `__iter__`.
fn collection_entries(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_iterator(rt, this, Pick::Entries)
}

fn map_for_each(rt: &mut Rt, this: Value, callback: Value, this_arg: Value) -> PyResult<Value> {
    for_each(rt, this, callback, this_arg, "Map.prototype.forEach callback is not a function")
}

/// `forEach(callback, thisArg)`: `callback(value, key, collection)` for each entry, including
/// entries added by the callback and excluding the ones it deletes first.
fn for_each(
    rt: &mut Rt,
    this: Value,
    callback: Value,
    this_arg: Value,
    not_callable: &'static str,
) -> PyResult<Value> {
    if !is_callable(rt, callback) {
        return Err(type_error(rt, not_callable));
    }
    let target = storage(rt, this)?;
    let mut cursor = Cursor::default();
    while let Some((key, value)) = table::of(&target).next(&mut cursor) {
        call_this(rt, callback, this_arg, &[value, key, this])?;
    }
    Ok(Value::UNDEFINED)
}

fn size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let count = len(rt, this)?;
    Ok(int_value(i64::try_from(count).unwrap_or(i64::MAX)))
}

// ---------------------------------------------------------------------------------------
// Set.
// ---------------------------------------------------------------------------------------

pub(super) static SET_METHODS: &[MethodDef] = &[
    MethodDef::static_method("__new__", NativeFn::Keywords(collection_new)),
    MethodDef::method("__init__", NativeFn::JsOneArg(set_init)),
    MethodDef::method("add", NativeFn::JsOneArg(set_add)),
    MethodDef::method("has", NativeFn::JsOneArg(collection_has)),
    MethodDef::method("delete", NativeFn::JsOneArg(collection_delete)),
    MethodDef::method("clear", NativeFn::JsNoArgs(collection_clear)),
    MethodDef::method("keys", NativeFn::JsNoArgs(collection_keys)),
    MethodDef::method("values", NativeFn::JsNoArgs(collection_keys)),
    MethodDef::method("entries", NativeFn::JsNoArgs(collection_entries)),
    MethodDef::method("forEach", NativeFn::JsTwoArgs(set_for_each)),
    MethodDef::method("__iter__", NativeFn::JsNoArgs(collection_keys)),
    MethodDef::method("__len__", NativeFn::NoArgs(size)),
    MethodDef::getter("size", size),
];

fn set_init(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    for_each_item(rt, iterable, |rt, item| {
        let key = Key::new(rt, item);
        table::of(&target).set(rt, target, key, key.value())
    })?;
    Ok(Value::NONE)
}

fn set_add(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let key = Key::new(rt, key);
    table::of(&target).set(rt, target, key, key.value())?;
    Ok(this)
}

fn set_for_each(rt: &mut Rt, this: Value, callback: Value, this_arg: Value) -> PyResult<Value> {
    for_each(rt, this, callback, this_arg, "Set.prototype.forEach callback is not a function")
}

// ---------------------------------------------------------------------------------------
// Iterators.
// ---------------------------------------------------------------------------------------

/// What an iterator yields per entry.
#[derive(Clone, Copy)]
enum Pick {
    Keys,
    Values,
    Entries,
}

/// A live `Map`/`Set` iterator: it sees entries added before it reaches them and skips
/// deleted ones; once exhausted it stays done.
struct Iter {
    table: Value,
    pick: Pick,
    cursor: Cell<Cursor>,
    done: Cell<bool>,
}

// SAFETY: `trace` reports the only GC edge, the table, which is never reassigned; the cells
// hold plain data; dropping frees nothing.
unsafe impl NativeObject for Iter {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.table);
    }
}

static ITERATOR_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_iter)),
    MethodDef::method("__next__", NativeFn::NoArgs(iterator_dunder_next)),
    MethodDef::method("next", NativeFn::NoArgs(iterator_next)),
];

fn new_iterator(rt: &mut Rt, this: Value, pick: Pick) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let key = if is_map(rt, this) { &MAP_ITERATOR_TYPE } else { &SET_ITERATOR_TYPE };
    let ty = registered(rt, key)?;
    let iterator = Iter { table: target, pick, cursor: Cell::new(Cursor::default()), done: Cell::new(false) };
    native::alloc(rt, ty, iterator)
}

/// The iterator payload of `this`.
fn iterator_of<'v>(rt: &mut Rt, this: &'v Value) -> PyResult<&'v Iter> {
    native::get::<Iter>(this).ok_or_else(|| type_error(rt, "not a Map or Set iterator"))
}

fn iterator_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iterator_of(rt, &this)?;
    Ok(this)
}

/// The iterator's next item, `None` once exhausted.
fn iterator_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let iterator = iterator_of(rt, &this)?;
    if iterator.done.get() {
        return Ok(None);
    }
    let mut cursor = iterator.cursor.get();
    let Some((key, value)) = table::of(&iterator.table).next(&mut cursor) else {
        iterator.done.set(true);
        return Ok(None);
    };
    iterator.cursor.set(cursor);
    Ok(Some(match iterator.pick {
        Pick::Keys => key,
        Pick::Values => value,
        Pick::Entries => list::from_slice(rt, &[key, value])?,
    }))
}

fn iterator_dunder_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    match iterator_step(rt, this)? {
        Some(item) => Ok(item),
        None => Err(rt.raise(Exc::StopIteration, ErrArg::Empty)),
    }
}

/// JS `next()`: a `{ value, done }` result.
fn iterator_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let item = iterator_step(rt, this)?;
    let result = dict::new(rt)?;
    let storage = Gc::<Dict>::exact(result).expect("fresh dict");
    put(rt, storage, "value", item.unwrap_or(Value::UNDEFINED))?;
    put(rt, storage, "done", Value::from_bool(item.is_none()))?;
    Ok(result)
}

/// Whether `value` is a JS `Map`.
pub fn is_map(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_MAP_TYPE)
}

/// Whether `value` is a JS `Set`.
pub fn is_set(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_SET_TYPE)
}

/// The entry of a `Map`/`Set` at `cursor` (`(key, value)`; a `Set` reports each member as
/// both), advancing it; entries added or deleted between calls are seen as iteration does.
///
/// # Errors
/// `TypeError` when `collection` is not a `Map` or `Set`; allocation failure of the table.
pub fn next_entry(rt: &mut Rt, collection: Value, cursor: &mut Cursor) -> PyResult<Option<(Value, Value)>> {
    let target = storage(rt, collection)?;
    Ok(table::of(&target).next(cursor))
}

/// The number of entries of a `Map`/`Set`.
///
/// # Errors
/// `TypeError` when `collection` is not a `Map` or `Set`; allocation failure of the table.
pub fn len(rt: &mut Rt, collection: Value) -> PyResult<usize> {
    let target = storage(rt, collection)?;
    Ok(table::of(&target).len())
}

// The trace operations share the interpreter's tables and key normalization; they decline
// only a key whose normalization would need a fallible bigint conversion.
pub(super) fn trace_storage(rt: &Rt, this: Value, map: bool) -> Option<Value> {
    let key = if map { &JS_MAP_TYPE } else { &JS_SET_TYPE };
    if type_rt(rt, key)? != rt.type_of(this) {
        return None;
    }
    // SAFETY: the exact collection type has a trailing storage field.
    let storage = unsafe { instance::field_unchecked(this, STORAGE) };
    native::get::<Table>(&storage).is_some().then_some(storage)
}

pub(super) fn trace_probe(rt: &Rt, storage: Value, key: Value) -> Option<Option<Value>> {
    Key::fast(rt, key).map(|key| table::of(&storage).get(key))
}

pub(super) fn trace_store(
    rt: &mut Rt,
    storage: Value,
    key: Value,
    value: Option<Value>,
) -> Option<PyResult<()>> {
    let key = Key::fast(rt, key)?;
    let value = value.unwrap_or(key.value());
    Some(table::of(&storage).set(rt, storage, key, value))
}

pub(super) fn trace_delete(rt: &mut Rt, storage: Value, key: Value) -> Option<bool> {
    let key = Key::fast(rt, key)?;
    Some(table::of(&storage).delete(rt, storage, key))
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
