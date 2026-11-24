//! Node's `events`, `stream`, `net` and `http` classes as natives (ADR 0200).
//!
//! Each Node constructor is an open class (`vm::binding::open`): a JS heap class whose
//! members are natives taking `this`, so `class X extends Readable` and ES5
//! `Readable.call(this, opts)` both work. Node-visible state stays where Node keeps it, in
//! own properties (`_events`, `_readableState`, …), and the hot state behind them lives in
//! sealed `#[native]` records.
//!
//! The helpers here are the JS protocol as these natives use it: interned keys, property
//! reads and writes, method calls that respect user overrides, `process.nextTick`, Node's
//! coded errors and catching what a callback throws.
//!
//! The thin TS modules (`node:events`, …) re-export these natives from `internal:node/<name>`
//! and add the helpers built from promises and async generators.

pub(crate) mod events;
pub(crate) mod http;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) mod net;
pub(crate) mod stream;

use core::cell::Cell;

use abi::Value;
use objects::{Gc, MethodDef, PyResult, Raised, Rt, dict, string::Str};

use super::ops_helpers::{get_prop, set_prop};
use super::{call_this, is_callable, state_rt, vm_of};
use crate::registry::StateKey;
use crate::state::VmThread;

/// `internal:node/<name>`: the native classes and functions the TS module `node:<name>`
/// re-exports, built once per interpreter; `None` for a name without natives.
///
/// Each module installs its classes when first imported, so a class whose base another
/// module exports (`net.Socket` extends `stream.Duplex`) can load that module then.
///
/// # Errors
/// Allocation failures and errors raised while the classes are built.
pub(super) fn module(vm: &mut VmThread, name: &str) -> Option<PyResult<Value>> {
    static EVENTS: StateKey = StateKey::new("js.node.events.module");
    static STREAM: StateKey = StateKey::new("js.node.stream.module");
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    static NET: StateKey = StateKey::new("js.node.net.module");
    static HTTP: StateKey = StateKey::new("js.node.http.module");
    let (key, export): (&'static StateKey, fn(&mut VmThread, Value) -> PyResult<()>) = match name {
        "events" => (&EVENTS, events::export),
        "stream" => (&STREAM, stream::export),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        "net" => (&NET, net::export),
        "http" => (&HTTP, http::export),
        _ => return None,
    };
    let cached = vm.state(key);
    if !cached.is_unbound() {
        return Some(Ok(cached));
    }
    Some(abi::rooted(vm, 1, |vm, roots| {
        let module = dict::new(&mut vm.rt)?;
        roots.set(0, module);
        export(vm, module)?;
        vm.set_state(key, module);
        Ok(module)
    }))
}

/// The export `name` of the module `specifier`, loaded if need be: the base of a class
/// whose parent another module defines (`base = ...` of an open class).
///
/// # Errors
/// Loading the module; `AttributeError` when it has no such export.
pub(crate) fn export_of(vm: &mut VmThread, specifier: &'static str, name: &'static str) -> PyResult<Value> {
    let exported = exports(vm, specifier)?;
    let key = super::name(&mut vm.rt, name)?;
    let value = get_prop(&mut vm.rt, exported, key)?;
    if value.is_undefined() {
        return Err(vm.rt.raise(
            objects::Exc::AttributeError,
            format_args!("module '{specifier}' has no export '{name}'"),
        ));
    }
    Ok(value)
}

/// The export namespace of the module `specifier`, loaded if need be and then kept in a
/// per-interpreter table keyed by the interned specifier, so the natives that read exports
/// per call (a lookup function, `Buffer`) pay one probe.
///
/// # Errors
/// Loading the module.
fn exports(vm: &mut VmThread, specifier: &'static str) -> PyResult<Value> {
    static EXPORTS: StateKey = StateKey::new("js.node.exports");
    let table = match Gc::<dict::Dict>::exact(vm.state(&EXPORTS)) {
        Some(table) => table,
        None => {
            let table = dict::new(&mut vm.rt)?;
            vm.set_state(&EXPORTS, table);
            Gc::<dict::Dict>::exact(table).expect("fresh dict")
        }
    };
    let key = super::name(&mut vm.rt, specifier)?;
    if let Some(Some(found)) = dict::lookup_fast(&vm.rt, table, key) {
        return Ok(found);
    }
    let module = super::library::load(vm, specifier)?;
    let exported = super::modules::exported(&mut vm.rt, module)?;
    abi::rooted(&mut vm.rt, 1, |rt, held| {
        held.set(0, exported);
        dict::setitem(rt, table, key, held[0])
    })?;
    Ok(exported)
}

/// Calls the function export `name` of the module `specifier` (loaded if need be) with
/// `this` undefined: the cold paths natives leave in TS (`internal:events`, `node:timers`).
///
/// # Errors
/// Loading the module; a missing export; what the function throws.
pub(crate) fn call_export(rt: &mut Rt, specifier: &'static str, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let function = export_of(vm_of(rt), specifier, name)?;
    call_this(rt, function, Value::UNDEFINED, args)
}

/// Sets `module[name] = value` on a module dict being built.
///
/// # Errors
/// Allocation failures.
pub(crate) fn export(rt: &mut Rt, module: Value, name: &'static str, value: Value) -> PyResult<()> {
    let key = super::name(rt, name)?;
    let module = Gc::<dict::Dict>::exact(module).expect("internal:node is a dict");
    dict::setitem(rt, module, key, value)
}

/// Exports the native functions `defs` under their names.
///
/// # Errors
/// Allocation failures.
pub(crate) fn export_functions(rt: &mut Rt, module: Value, defs: &'static [MethodDef]) -> PyResult<()> {
    for def in defs {
        let function = objects::descr::new_native_function(rt, def, Value::NONE)?;
        abi::rooted(rt, 1, |rt, held| {
            held.set(0, function);
            export(rt, module, def.name, held[0])
        })?;
    }
    Ok(())
}

/// What a [`Key`] makes.
#[derive(Clone, Copy)]
enum KeyKind {
    /// An interned string.
    Name,
    /// A fresh symbol with this description (`Symbol('kCapture')`).
    Symbol,
    /// `Symbol.for(text)`.
    Registered,
}

/// A property key a native reads, made once per interpreter and kept there.
///
/// ```ignore
/// static EVENTS: Key = Key::name("_events");
/// static CAPTURE: Key = Key::symbol("kCapture");
/// let events = node::get(rt, this, EVENTS.get(rt)?)?;
/// ```
pub(crate) struct Key {
    state: StateKey,
    text: &'static str,
    kind: KeyKind,
}

impl Key {
    /// The interned string `text`.
    pub(crate) const fn name(text: &'static str) -> Self {
        Self { state: StateKey::new(text), text, kind: KeyKind::Name }
    }

    /// A symbol of its own, described `description`.
    pub(crate) const fn symbol(description: &'static str) -> Self {
        Self { state: StateKey::new(description), text: description, kind: KeyKind::Symbol }
    }

    /// `Symbol.for(key)`.
    pub(crate) const fn registered(key: &'static str) -> Self {
        Self { state: StateKey::new(key), text: key, kind: KeyKind::Registered }
    }

    /// This interpreter's key.
    ///
    /// # Errors
    /// Allocation failures the first time.
    #[inline]
    pub(crate) fn get(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let key = state_rt(rt, &self.state);
        if key.is_unbound() { self.make(rt) } else { Ok(key) }
    }

    #[cold]
    fn make(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let key = match self.kind {
            KeyKind::Name => super::name(rt, self.text)?,
            KeyKind::Symbol => super::symbols::new_described(rt, self.text)?,
            KeyKind::Registered => super::symbols::for_key(rt, self.text)?,
        };
        vm_of(rt).set_state(&self.state, key);
        Ok(key)
    }
}

/// An own property a native reads and writes on many receivers (`_events`,
/// `_readableState`), with an inline cache: the class version and inline index of the last
/// class instance it was found in as an inline field. While the class keeps that version
/// and the slot holds a value, the field is that slot (no prototype descriptor overrides
/// it: [`ops_helpers::inline_field_slot`]); anything else takes the JS property protocol.
///
/// ```ignore
/// static EVENTS: Field = Field::new("_events");
/// let events = EVENTS.get(rt, this)?;
/// EVENTS.set(rt, this, table)?;
/// ```
///
/// [`ops_helpers::inline_field_slot`]: super::ops_helpers::inline_field_slot
pub(crate) struct Field {
    state: StateKey,
    text: &'static str,
}

/// A [`Field`]'s interpreter state: its key and its cache.
struct FieldCache {
    key: Value,
    version: Cell<u32>,
    index: Cell<u32>,
}

// SAFETY: the key is the only edge, fixed at allocation; the cells hold scalars.
unsafe impl objects::native::NativeObject for FieldCache {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.key);
    }
}

static FIELD_CACHE_TYPE: crate::registry::TypeKey = crate::registry::TypeKey::new("js.node.FieldCache");

impl Field {
    /// The own property named `text`.
    pub(crate) const fn new(text: &'static str) -> Self {
        Self { state: StateKey::new(text), text }
    }

    /// This interpreter's cache object (a `FieldCache`), made on first use; the
    /// interpreter state keeps it alive.
    #[inline]
    fn cache(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let held = state_rt(rt, &self.state);
        if held.is_unbound() { self.make(rt) } else { Ok(held) }
    }

    /// The payload of a [`Self::cache`] object.
    #[inline(always)]
    fn payload(held: &Value) -> &FieldCache {
        // SAFETY: only `make` stores under a field's key, and it stores a `FieldCache`.
        unsafe { objects::native::get_unchecked::<FieldCache>(held) }
    }

    #[cold]
    fn make(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let ty = match super::type_rt(rt, &FIELD_CACHE_TYPE) {
            Some(ty) => ty,
            None => {
                let ty = objects::typeops::new_static_type(rt, &objects::typeops::StaticTypeSpec {
                    name: "FieldCache",
                    module: "js",
                    doc: None,
                    layout: objects::native::layout(0),
                    flags: objects::TypeFlags::NONE,
                    methods: &[],
                }, &[])?;
                vm_of(rt).register_type(&FIELD_CACHE_TYPE, ty);
                ty
            }
        };
        let key = super::name(rt, self.text)?;
        let cache = FieldCache { key, version: Cell::new(0), index: Cell::new(0) };
        let held = objects::native::alloc(rt, ty, cache)?;
        vm_of(rt).set_state(&self.state, held);
        Ok(held)
    }

    /// The interned name.
    ///
    /// # Errors
    /// Allocation failures the first time.
    #[inline]
    pub(crate) fn key(&'static self, rt: &mut Rt) -> PyResult<Value> {
        self.cache(rt).map(|held| Self::payload(&held).key)
    }

    /// The inline slot of `obj` the cache names, when it still applies.
    #[inline(always)]
    fn slot(cache: &FieldCache, obj: Value) -> Option<u32> {
        let instance = Gc::<objects::instance::Instance>::downcast(obj)?;
        let version = instance.ty().version.get();
        (version != 0 && version == cache.version.get()).then(|| cache.index.get())
    }

    /// Records where `obj` holds the field, for the next receiver of its class.
    fn learn(rt: &mut Rt, cache: &FieldCache, obj: Value) {
        if let Some(name) = Gc::<Str>::exact(cache.key)
            && let Some((index, version)) = super::ops_helpers::inline_field_slot(rt, obj, name)
            && version != 0
        {
            cache.version.set(version);
            cache.index.set(index);
        }
    }

    /// `obj[name]`.
    ///
    /// # Errors
    /// What the property read throws (getters, proxies, `undefined`/`null` receivers).
    #[inline]
    pub(crate) fn get(&'static self, rt: &mut Rt, obj: Value) -> PyResult<Value> {
        let held = self.cache(rt)?;
        let cache = Self::payload(&held);
        if let Some(index) = Self::slot(cache, obj)
            && let Some(value) = objects::instance::inline_value(obj, index)
        {
            return Ok(value);
        }
        let value = get_prop(rt, obj, cache.key)?;
        Self::learn(rt, cache, obj);
        Ok(value)
    }

    /// `obj[name] = value`.
    ///
    /// # Errors
    /// What the assignment throws (setters, frozen objects, `undefined`/`null` receivers).
    #[inline]
    pub(crate) fn set(&'static self, rt: &mut Rt, obj: Value, value: Value) -> PyResult<()> {
        let held = self.cache(rt)?;
        let cache = Self::payload(&held);
        // The store overwrites the slot, or appends it when it is the instance's next one
        // (a fresh receiver being initialized); a retired or out-of-order slot declines.
        if let Some(index) = Self::slot(cache, obj)
            && objects::instance::set_inline_value(rt, obj, index, value)
        {
            return Ok(());
        }
        set_prop(rt, obj, cache.key, value)?;
        Self::learn(rt, cache, obj);
        Ok(())
    }
}

/// `obj[key]`.
///
/// # Errors
/// What the property read throws (getters, proxies, `undefined`/`null` receivers).
#[inline]
pub(crate) fn get(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    get_prop(rt, obj, key)
}

/// `obj[key] = value`.
///
/// # Errors
/// What the assignment throws (setters, frozen objects, `undefined`/`null` receivers).
#[inline]
pub(crate) fn set(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<()> {
    set_prop(rt, obj, key, value)
}

/// `delete obj[key]`; whether the property is gone.
///
/// # Errors
/// `TypeError` for a non-configurable property; what a Proxy trap throws.
pub(crate) fn delete(rt: &mut Rt, obj: Value, key: Value) -> PyResult<bool> {
    super::js_delete_prop(rt, Value::NONE, &[obj, key]).map(|deleted| deleted == Value::TRUE)
}

/// `LengthOfArrayLike(value)`.
///
/// # Errors
/// What reading `length` or converting it throws.
pub(crate) fn length(rt: &mut Rt, value: Value) -> PyResult<f64> {
    let key = super::name(rt, "length")?;
    let length = get_prop(rt, value, key)?;
    let length = if length.is_int() { length.as_int() as f64 } else { super::js_to_number(rt, length)? };
    Ok(if length.is_nan() { 0.0 } else { length.trunc().clamp(0.0, 9_007_199_254_740_991.0) })
}

/// `ToNumber(value) + delta` (`++x`, `x -= 1` on a number property).
///
/// # Errors
/// What converting `value` throws.
#[inline]
pub(crate) fn add_number(rt: &mut Rt, value: Value, delta: i64) -> PyResult<Value> {
    if value.is_int()
        && let Some(sum) = value.as_int().checked_add(delta).and_then(Value::int)
    {
        return Ok(sum);
    }
    let sum = super::js_to_number(rt, value)? + delta as f64;
    Ok(number(sum))
}

/// Whether `value` is a number equal to `n`.
#[inline]
pub(crate) fn number_is(value: Value, n: i64) -> bool {
    (value.is_int() && value.as_int() == n) || (value.is_float() && value.as_f64() == n as f64)
}

/// `obj[key](...args)`: the method found by property lookup, so a user override runs.
///
/// # Errors
/// `TypeError` when the property is not callable; what the method throws.
pub(crate) fn call_method(rt: &mut Rt, obj: Value, key: Value, args: &[Value]) -> PyResult<Value> {
    let method = get_prop(rt, obj, key)?;
    if !is_callable(rt, method) {
        return Err(not_a_function(rt, key));
    }
    call_this(rt, method, obj, args)
}

/// `TypeError: <key> is not a function`.
#[cold]
pub(crate) fn not_a_function(rt: &mut Rt, key: Value) -> Raised {
    let shown = super::ops_helpers::to_text(rt, key).unwrap_or_default();
    super::type_error(rt, format_args!("{shown} is not a function"))
}

/// Throws the JS value `value` (`throw value`).
#[cold]
pub(crate) fn throw(rt: &mut Rt, value: Value) -> Raised {
    match super::wrap_thrown_value(rt, value) {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// The JS value of the exception a callback just raised (what `catch (e)` binds). An
/// uncatchable exception (`SystemExit`, interrupts) stays pending and comes back as `Err`.
///
/// # Errors
/// The uncatchable exception.
pub(crate) fn caught(rt: &mut Rt) -> PyResult<Value> {
    super::promise::caught(vm_of(rt))
}

/// `process.nextTick(callback, ...args)`.
///
/// # Errors
/// Allocation failures; what an `async_hooks` init hook throws.
pub(crate) fn next_tick(rt: &mut Rt, callback: Value, args: &[Value]) -> PyResult<()> {
    super::host::schedule_tick(rt, callback, args)
}

/// Calls the export `name` of `internal:errors` (Node's error factories) and returns the
/// error it makes, for a native to throw.
///
/// # Errors
/// Loading the module; what the factory throws.
pub(crate) fn node_error(rt: &mut Rt, name: &'static str, args: &[Value]) -> PyResult<Value> {
    call_export(rt, "internal:errors", name, args)
}

/// Validates `value` with `internal:validators`' `name(value, ...args)` (cold paths only:
/// the natives test the accepted types themselves first).
///
/// # Errors
/// The validator's error.
#[cold]
pub(crate) fn validate(rt: &mut Rt, name: &'static str, args: &[Value]) -> PyResult<()> {
    call_export(rt, "internal:validators", name, args).map(drop)
}

/// A plain object (`{}`) with `Object.prototype`.
///
/// # Errors
/// Allocation failures.
pub(crate) fn new_object(rt: &mut Rt) -> PyResult<Value> {
    dict::new(rt)
}

/// An object with a null prototype (`{ __proto__: null }`).
///
/// # Errors
/// Allocation failures.
pub(crate) fn new_null_object(rt: &mut Rt) -> PyResult<Value> {
    super::new_proto_dict_rt(rt, Value::NONE)
}

/// A number value from an `f64`, an immediate int when integral and in range.
#[inline]
pub(crate) fn number(f: f64) -> Value {
    super::number_value(f)
}

/// `undefined` or `null`.
#[inline(always)]
pub(crate) const fn is_nullish(value: Value) -> bool {
    value.is_undefined() || value.is_none()
}

/// Whether `callable` is the native function made from `def`, so a native may run the
/// definition's Rust body directly instead of calling through the JS protocol.
#[inline]
pub(crate) fn is_native(callable: Value, def: &'static MethodDef) -> bool {
    objects::descr::native_def(callable).is_some_and(|found| core::ptr::eq(found, def))
}

/// Whether `value` is the string `text`.
#[inline]
pub(crate) fn str_is(value: Value, text: &str) -> bool {
    Gc::<Str>::exact(value).is_some_and(|string| super::str_is(string, text))
}
