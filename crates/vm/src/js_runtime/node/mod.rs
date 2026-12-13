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
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(crate) mod fs;
pub(crate) mod http;
mod ic;
pub(crate) mod net;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod os;
mod path;
mod path_win32;
mod querystring;
pub(crate) mod stream;
mod url;
pub(crate) mod util;
mod warning;

use abi::Value;
use objects::{Gc, MethodDef, PyResult, Raised, Rt, dict, string::Str};

use super::ops_helpers::get_prop;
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
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
    static FS: StateKey = StateKey::new("js.node.fs.module");
    static STREAM: StateKey = StateKey::new("js.node.stream.module");
    static NET: StateKey = StateKey::new("js.node.net.module");
    static HTTP: StateKey = StateKey::new("js.node.http.module");
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    static OS: StateKey = StateKey::new("js.node.os.module");
    static PATH: StateKey = StateKey::new("js.node.path.module");
    static URL: StateKey = StateKey::new("js.node.url.module");
    static QUERYSTRING: StateKey = StateKey::new("js.node.querystring.module");
    static UTIL: StateKey = StateKey::new("js.node.util.module");
    static WARNING: StateKey = StateKey::new("js.node.warning.module");
    let (key, export): (&'static StateKey, fn(&mut VmThread, Value) -> PyResult<()>) = match name {
        "events" => (&EVENTS, events::export),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
        "fs" => (&FS, fs::export),
        "stream" => (&STREAM, stream::export),
        "net" => (&NET, net::export),
        "http" => (&HTTP, http::export),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        "os" => (&OS, os::export),
        "path" => (&PATH, path::export),
        "url" => (&URL, url::export),
        "querystring" => (&QUERYSTRING, querystring::export),
        "util" => (&UTIL, util::export),
        "warning" => (&WARNING, warning::export),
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
/// `_readableState`): [`get`] and [`set`] of its key.
///
/// ```ignore
/// static EVENTS: Field = Field::new("_events");
/// let events = EVENTS.get(rt, this)?;
/// EVENTS.set(rt, this, table)?;
/// ```
pub(crate) struct Field(Key);

impl Field {
    /// The own property named `text`.
    pub(crate) const fn new(text: &'static str) -> Self {
        Self(Key::name(text))
    }

    /// The interned name.
    ///
    /// # Errors
    /// Allocation failures the first time.
    #[inline]
    pub(crate) fn key(&'static self, rt: &mut Rt) -> PyResult<Value> {
        self.0.get(rt)
    }

    /// `obj[name]`.
    ///
    /// # Errors
    /// What the property read throws (getters, proxies, `undefined`/`null` receivers).
    #[inline]
    pub(crate) fn get(&'static self, rt: &mut Rt, obj: Value) -> PyResult<Value> {
        let key = self.0.get(rt)?;
        get(rt, obj, key)
    }

    /// `obj[name] = value`.
    ///
    /// # Errors
    /// What the assignment throws (setters, frozen objects, `undefined`/`null` receivers).
    #[inline]
    pub(crate) fn set(&'static self, rt: &mut Rt, obj: Value, value: Value) -> PyResult<()> {
        let key = self.0.get(rt)?;
        set(rt, obj, key, value)
    }
}

/// `obj[key]`, through the property cache ([`ic`]).
///
/// # Errors
/// What the property read throws (getters, proxies, `undefined`/`null` receivers).
#[inline]
pub(crate) fn get(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    ic::get(rt, obj, key)
}

/// `obj[key] = value`, through the property cache ([`ic`]).
///
/// # Errors
/// What the assignment throws (setters, frozen objects, `undefined`/`null` receivers).
#[inline]
pub(crate) fn set(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<()> {
    ic::set(rt, obj, key, value)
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
    let (method, native_method) = ic::method(rt, obj, key)?;
    if native_method {
        // The class's method descriptor, run with the receiver as `obj.method(...)` runs it.
        return objects::call::call_with_self(rt, method, obj, args, Value::NONE);
    }
    if !is_callable(rt, method) {
        return Err(not_a_function(rt, key));
    }
    call_this(rt, method, obj, args)
}

/// The function definition an open class gives the prototype key `key`: what a native
/// compares a looked-up method with before running its Rust body directly.
fn member(class: &'static crate::binding::OpenClass, key: &str) -> &'static MethodDef {
    class.prototype.iter().find_map(|member| match member.kind {
        crate::binding::MemberKind::Method { def, .. } if member.key == key => Some(def),
        _ => None,
    }).expect("the open class declares this method")
}

/// `object.emit(event, ...args)` for native socket, stream and HTTP callbacks.
pub(crate) fn emit_value(rt: &mut Rt, obj: Value, event: Value, args: &[Value]) -> PyResult<Value> {
    static EMIT: Key = Key::name("emit");
    static DEF: std::sync::LazyLock<&MethodDef> =
        std::sync::LazyLock::new(|| member(events::EventEmitter::JS, "emit"));
    let key = EMIT.get(rt)?;
    let (method, descriptor) = ic::method(rt, obj, key)?;
    // The open class installs a native function with no bound receiver. In
    // particular a getter or JS bound replacement must still run normally.
    if matches!(objects::descr::native_entry(method),
        Some(objects::descr::NativeEntry::Bound { def, bound }) if bound.is_none() && core::ptr::eq(def, *DEF))
    {
        return events::emit(rt, obj, event, args).map(Value::from_bool);
    }
    if !descriptor && !is_callable(rt, method) {
        return Err(not_a_function(rt, key));
    }
    abi::rooted(rt, args.len() + 1, |rt, all| {
        all.set(0, event);
        all.copy_from_slice(1, args);
        if descriptor {
            objects::call::call_with_self(rt, method, obj, all, Value::NONE)
        } else {
            call_this(rt, method, obj, all)
        }
    })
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

/// A fresh ordinary object literal with fixed, ordered field names. Writable
/// exposes buffered entries to guest code, so share the keys, never the values.
pub(super) fn literal<const N: usize>(
    rt: &mut Rt, site: &'static StateKey, names: [&'static str; N], values: [Value; N],
) -> PyResult<Value> {
    let template = Gc::<dict::FrozenDict>::downcast(state_rt(rt, site));
    if let Some(template) = template
        && let Some(value) = dict::try_from_literal_template(rt, template, &values)
    {
        return Ok(value);
    }
    abi::rooted(rt, N, |rt, roots| {
        roots.copy_from_slice(0, &values);
        let template = match template {
            Some(template) => template,
            None => {
                let mut keys = [Value::UNBOUND; N];
                for (key, name) in keys.iter_mut().zip(names) { *key = super::name(rt, name)?; }
                let template = dict::literal_template(rt, keys.into_iter())?;
                vm_of(rt).set_state(site, template);
                Gc::downcast(template).expect("literal keys")
            }
        };
        dict::from_literal_template(rt, template, roots)
    })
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
