//! The JavaScript operations Node-API (`crates/napi`) is built on.
//!
//! The C API reaches JS values only through these functions, which keep JavaScript's
//! semantics (the same paths compiled JS code takes). What has a natural JavaScript spelling
//! (defining a property from a descriptor, enumerating keys, building typed arrays, dates,
//! errors) lives in the self-hosted `internal:napi` ([`helper`]); `internal:napi-natives`
//! ([`natives`]) is its Rust side (`process.dlopen`).

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{
    Gc, MethodDef, NativeFn, PyResult, Raised, Rt, TypeFlags, attribute,
};

use super::buffers::{self, ElemKind};
use super::napi_hooks::{addons_disabled, napi_hooks};
use super::ops_helpers::{self, binop};
use super::{
    add_natives, arg, arguments, bigint, builtins_dict, date, is_callable, js_new, js_new_result,
    library, name, new_proto_dict_rt, promise, rust_text, symbols, type_error, vm_of,
    weak_collections, wrap_thrown_value,
};
use crate::VmThread;
use crate::function::Function;
use crate::registry::StateKey;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use super::event_loop::uv_loop;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use super::remote::{Remote, RemoteTask, hold_work, release_work, remote};

/// The functions made by `napi_create_function`, weakly mapped to their records.
static FUNCTIONS: StateKey = StateKey::new("js.napi.functions");
/// The `internal:napi-natives` dict, built once per interpreter.
static NATIVES: StateKey = StateKey::new("js.napi.natives");
/// The first function [`register_function`] recorded: every Node-API function is a closure
/// of its code (`makeFunction`'s wrapper), which [`direct_call`] recognizes.
static WRAPPER: StateKey = StateKey::new("js.napi.wrapper");

/// `typeof`, as Node-API's `napi_valuetype` sees it (externals are objects here; the C API
/// tells them apart).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsType {
    /// `undefined`.
    Undefined,
    /// `null`.
    Null,
    /// A boolean.
    Boolean,
    /// A number.
    Number,
    /// A string.
    String,
    /// A symbol.
    Symbol,
    /// An object that is not callable.
    Object,
    /// A callable object.
    Function,
    /// A `BigInt`.
    BigInt,
}

/// The JS type of `value` (`typeof`, with `null` apart).
#[must_use]
pub fn js_type(rt: &Rt, value: Value) -> JsType {
    if value.is_undefined() {
        JsType::Undefined
    } else if value.is_none() {
        JsType::Null
    } else if value.is_bool() {
        JsType::Boolean
    } else if value.is_int() || value.is_float() || value.is_bigint() {
        JsType::Number
    } else if value.is_str() {
        JsType::String
    } else if bigint::integer(value).is_some() {
        JsType::BigInt
    } else if symbols::is_symbol(rt, value) {
        JsType::Symbol
    } else if !value.is_heap() {
        JsType::Undefined
    } else if is_callable(rt, value) {
        JsType::Function
    } else {
        JsType::Object
    }
}

/// The VM thread a runtime handed to a native belongs to.
pub fn vm(rt: &mut Rt) -> &mut VmThread {
    vm_of(rt)
}

/// Installs the JS runtime on this thread if it is not yet.
///
/// # Errors
/// Installation failures.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    super::ensure_installed(vm)
}

/// `globalThis`.
///
/// # Errors
/// Installation failures.
pub fn global(vm: &mut VmThread) -> PyResult<Value> {
    builtins_dict(vm)
}

/// The export `export` of `internal:napi`.
///
/// # Errors
/// Loading failures of the library module.
pub fn helper(vm: &mut VmThread, export: &'static str) -> PyResult<Value> {
    let module = library::load(vm, "internal:napi")?;
    let key = name(&mut vm.rt, export)?;
    attribute::getattr(&mut vm.rt, module, key)
}

/// A JS number for `f` (an immediate int when integral and in range).
#[must_use]
pub fn number(f: f64) -> Value {
    super::number_value(f)
}

/// A JS number for `i`.
#[must_use]
pub fn integer(i: i64) -> Value {
    super::int_value(i)
}

/// The value of a JS number, `None` for anything else.
#[must_use]
pub fn number_of(rt: &mut Rt, value: Value) -> Option<f64> {
    if let Some(f) = ops_helpers::number_of(value) {
        return Some(f);
    }
    if value.is_bigint() {
        return objects::int::to_f64(rt, value).ok();
    }
    None
}

/// A JS string from UTF-16 code units (lone surrogates kept).
///
/// # Errors
/// Allocation failures.
pub fn string_from_utf16(rt: &mut Rt, units: &[u16]) -> PyResult<Value> {
    super::from_utf16(rt, units)
}

/// A string's text, lone surrogates replaced by U+FFFD.
#[must_use]
pub fn string_text(text: Gc<Str>) -> String {
    rust_text(text)
}

/// `object[key]`.
///
/// # Errors
/// Whatever the property read throws.
pub fn get(rt: &mut Rt, object: Value, key: Value) -> PyResult<Value> {
    ops_helpers::get_elem(rt, object, key)
}

/// `object[key] = value`.
///
/// # Errors
/// Whatever the property write throws.
pub fn set(rt: &mut Rt, object: Value, key: Value, value: Value) -> PyResult<()> {
    ops_helpers::set_elem(rt, object, key, value)
}

/// `key in object` (`object` must be an object).
///
/// # Errors
/// Whatever the lookup throws.
pub fn has(rt: &mut Rt, object: Value, key: Value) -> PyResult<bool> {
    ops_helpers::has_property(rt, object, key)
}

/// `delete object[key]`.
///
/// # Errors
/// Whatever the deletion throws.
pub fn delete(rt: &mut Rt, object: Value, key: Value) -> PyResult<bool> {
    super::js_delete_prop(rt, Value::UNDEFINED, &[object, key]).map(|deleted| deleted == Value::TRUE)
}

/// `f.call(this, ...args)`.
///
/// # Errors
/// Whatever the call throws.
pub fn call(rt: &mut Rt, f: Value, this: Value, args: &[Value]) -> PyResult<Value> {
    super::call_this(rt, f, this, args)
}

/// `new ctor(...args)`.
///
/// # Errors
/// Whatever the construction throws.
pub fn construct(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Value> {
    let mut window = Vec::with_capacity(args.len() + 1);
    window.push(ctor);
    window.extend_from_slice(args);
    let mut roots = abi::RootRange::new(window.as_ptr(), window.len());
    // SAFETY: `window` is not resized while linked; unlinked below on every path.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = js_new(rt, Value::UNDEFINED, &window);
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}

/// `value instanceof ctor`.
///
/// # Errors
/// `TypeError` for a non-callable `ctor`; whatever `Symbol.hasInstance` throws.
pub fn instance_of(rt: &mut Rt, value: Value, ctor: Value) -> PyResult<bool> {
    binop(rt, compiler::opflags::JS_OP_INSTANCEOF, value, ctor).map(|result| result == Value::TRUE)
}

/// `a === b`.
#[must_use]
pub fn strict_equals(a: Value, b: Value) -> bool {
    ops_helpers::js_strict_eq(a, b)
}

/// `ToBoolean`.
#[must_use]
pub fn truthy(value: Value) -> bool {
    ops_helpers::js_truthy(value)
}

/// `ToNumber`.
///
/// # Errors
/// Whatever the conversion throws.
pub fn to_number(rt: &mut Rt, value: Value) -> PyResult<f64> {
    ops_helpers::js_to_number(rt, value)
}

/// `ToString`.
///
/// # Errors
/// Whatever the conversion throws.
pub fn to_string(rt: &mut Rt, value: Value) -> PyResult<Value> {
    ops_helpers::js_to_string(rt, value)
}

/// Throws the JS value `value` (`throw value`).
pub fn throw(rt: &mut Rt, value: Value) -> Raised {
    match wrap_thrown_value(rt, value) {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// Takes the pending exception as the JS value a `catch` would see.
pub fn take_thrown(rt: &mut Rt) -> Value {
    let exception = rt.take_exception();
    promise::unwrap_thrown(rt, exception)
}

/// Reports `value` as an uncaught exception of this thread's host (`process`'s
/// `uncaughtException`, else the default report and exit code 1).
///
/// # Errors
/// Uncatchable exceptions.
pub fn report_uncaught(vm: &mut VmThread, value: Value) -> PyResult<()> {
    // The raise is not propagated: it only makes `value` the pending exception, which the
    // report consumes.
    let _pending: Raised = throw(&mut vm.rt, value);
    super::host::report_pending_uncaught(vm)
}

/// Runs a microtask checkpoint (the end of Node's callback scope).
///
/// # Errors
/// Uncatchable exceptions.
pub fn checkpoint(vm: &mut VmThread) -> PyResult<()> {
    super::host::checkpoint(vm)
}

/// `Array.isArray(value)` (proxies excluded).
#[must_use]
pub fn is_array(rt: &Rt, value: Value) -> bool {
    arguments::is_array(rt, value)
}

/// The length of an exact JS array.
#[must_use]
pub fn array_length(value: Value) -> Option<usize> {
    Gc::<List>::exact(value).map(list::len)
}

/// `new Array(length)`.
///
/// # Errors
/// Allocation failures.
pub fn new_array(rt: &mut Rt, length: usize) -> PyResult<Value> {
    let items = list::with_capacity(rt, 0)?;
    list::resize_js(rt, items, length)?;
    Ok(items.value(rt))
}

/// A plain object (`{}`).
///
/// # Errors
/// Allocation failures.
pub fn new_object(rt: &mut Rt) -> PyResult<Value> {
    dict::new(rt)
}

/// Whether `value` was made by an `Error` constructor (Node's `IsNativeError`).
#[must_use]
pub fn is_error(rt: &Rt, value: Value) -> bool {
    value.is_heap() && rt.has_type_flags(value, TypeFlags::BASE_EXC_SUBCLASS)
}

/// Whether `value` is a `Date`.
#[must_use]
pub fn is_date(rt: &Rt, value: Value) -> bool {
    date::is_date(rt, value)
}

/// The time value of a `Date`.
#[must_use]
pub fn date_value(rt: &Rt, value: Value) -> f64 {
    date::time_value(rt, value)
}

/// Whether `value` is a promise.
#[must_use]
pub fn is_promise(rt: &Rt, value: Value) -> bool {
    promise::is_promise(rt, value)
}

/// A pending promise.
///
/// # Errors
/// Allocation failures.
pub fn new_promise(vm: &mut VmThread) -> PyResult<Value> {
    promise::new_promise(vm)
}

/// Resolves `p` with `value` (adopting a thenable).
///
/// # Errors
/// Uncatchable exceptions.
pub fn resolve(vm: &mut VmThread, p: Value, value: Value) -> PyResult<()> {
    promise::resolve(vm, p, value)
}

/// Rejects `p` with `reason`.
///
/// # Errors
/// Uncatchable exceptions.
pub fn reject(vm: &mut VmThread, p: Value, reason: Value) -> PyResult<()> {
    promise::reject(vm, p, reason)
}

/// A JS `BigInt` holding the exact Python integer `int`.
///
/// # Errors
/// Allocation failures.
pub fn bigint(rt: &mut Rt, int: Value) -> PyResult<Value> {
    bigint::from_int(rt, int)
}

/// The Python integer behind a JS `BigInt`.
#[must_use]
pub fn bigint_value(value: Value) -> Option<Value> {
    bigint::integer(value)
}

/// Whether `value` is a symbol.
#[must_use]
pub fn is_symbol(rt: &Rt, value: Value) -> bool {
    symbols::is_symbol(rt, value)
}

/// The geometry of a typed array or `DataView`.
pub struct View {
    /// The viewed `ArrayBuffer` (`undefined` while unconstructed).
    pub buffer: Value,
    /// The element kind; `None` for a `DataView`.
    pub kind: Option<ElemKind>,
    /// The first viewed byte of the buffer (0 when out of bounds).
    pub byte_offset: usize,
    /// Elements (bytes for a `DataView`); 0 when out of bounds.
    pub length: usize,
}

/// The view `value` is, if it is a typed array or a `DataView`.
///
/// # Errors
/// Allocation failures when first exposing the viewed buffer.
pub fn view(rt: &mut Rt, value: Value) -> PyResult<Option<View>> {
    let Some(parts) = buffers::view_parts(rt, value)? else { return Ok(None) };
    let current = buffers::typed_array(&value).map(buffers::JsTypedArray::length);
    Ok(Some(match parts {
        Some(parts) => {
            let length = match parts.length {
                Some(length) => length,
                None => current.unwrap_or_else(|| {
                    buffers::array_buffer(&parts.buffer)
                        .map_or(0, |buffer| buffer.byte_len().saturating_sub(parts.byte_offset))
                }),
            };
            View { buffer: parts.buffer, kind: parts.kind, byte_offset: parts.byte_offset, length }
        }
        None => View {
            buffer: buffers::typed_array(&value).map_or(Value::UNDEFINED, buffers::JsTypedArray::published_buffer),
            kind: buffers::typed_array(&value).map(buffers::JsTypedArray::kind),
            byte_offset: 0,
            length: 0,
        },
    }))
}

/// A new weak identity map (an ephemeron table, as a `WeakMap`'s): a value is reachable
/// through it only while its key is reachable otherwise.
///
/// # Errors
/// Allocation failures.
pub fn weak_map(rt: &mut Rt) -> PyResult<Value> {
    weak_collections::new_map(rt)
}

/// The value `map` holds for the heap object `key`.
///
/// # Errors
/// `TypeError` when `map` is not a weak map.
pub fn weak_get(rt: &mut Rt, map: Value, key: Value) -> PyResult<Option<Value>> {
    weak_collections::get(rt, map, key)
}

/// Sets the value `map` holds for the heap object `key`.
///
/// # Errors
/// `TypeError` when `map` is not a weak map or `key` is not a heap object.
pub fn weak_put(rt: &mut Rt, map: Value, key: Value, value: Value) -> PyResult<()> {
    weak_collections::put(rt, map, key, value)
}

/// Records `function` (made by `internal:napi`'s `makeFunction`) as the Node-API function
/// `record` describes, so `new function(...)` runs [`super::NapiHooks::construct`].
///
/// # Errors
/// Allocation failures.
pub fn register_function(vm: &mut VmThread, function: Value, record: Value) -> PyResult<()> {
    let mut map = vm.state(&FUNCTIONS);
    if map.is_unbound() {
        map = weak_collections::new_map(&mut vm.rt)?;
        vm.set_state(&FUNCTIONS, map);
    }
    weak_collections::put(&mut vm.rt, map, function, record)?;
    if vm.state(&WRAPPER).is_unbound() && Gc::<Function>::exact(function).is_some() {
        vm.set_state(&WRAPPER, function);
    }
    Ok(())
}

/// Whether `function` is a Node-API function: a closure of `makeFunction`'s wrapper, which
/// [`register_function`] records as it is made. Pure; a call of it runs no frame of its own
/// ([`direct_call`]).
#[must_use]
pub fn is_function(vm: &VmThread, function: Gc<Function>) -> bool {
    Gc::<Function>::exact(vm.state(&WRAPPER)).is_some_and(|wrapper| wrapper.code() == function.code())
}

/// A positional call of `function` with receiver `receiver` (`None`: a plain call) and
/// `args`, run as its body would run it when it is a Node-API function (`makeFunction`'s
/// wrapper: `call(record, this, args)`), straight into [`super::NapiHooks::call`] without
/// the wrapper's frame and rest array. `None`, with nothing done, for every other function.
///
/// The wrapper is `JS_THIS` code without `METHOD`, so a plain call binds `undefined`.
pub(crate) fn direct_call(
    vm: &mut VmThread,
    function: Gc<Function>,
    receiver: Option<Value>,
    args: &[Value],
) -> Option<PyResult<Value>> {
    if !is_function(vm, function) {
        return None;
    }
    let hooks = napi_hooks()?;
    let map = vm.state(&FUNCTIONS);
    let rt = &mut vm.rt;
    let record = weak_collections::get(rt, map, function.value(rt)).ok()??;
    // The receiver and arguments may lie in native storage: rooted until the callback holds
    // them in handles.
    let this = receiver.unwrap_or(Value::UNDEFINED);
    let mut this_root = abi::RootRange::new(&raw const this, 1);
    let mut args_root = abi::RootRange::new(args.as_ptr(), args.len());
    // SAFETY: both ranges and their storage outlive the links; unlinked in reverse order.
    unsafe {
        rt.th.link_roots(&raw mut this_root);
        rt.th.link_roots(&raw mut args_root);
    }
    let result = (hooks.call)(rt, record, this, args);
    // SAFETY: linked above.
    unsafe {
        rt.th.unlink_roots(&raw mut args_root);
        rt.th.unlink_roots(&raw mut this_root);
    }
    Some(result)
}

/// `new ctor(...args)` of a Node-API function: a receiver inheriting `ctor.prototype`, passed
/// to the C callback with `new.target` set. `None` for every other function.
pub(super) fn construct_hook(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(hooks) = napi_hooks() else { return Ok(None) };
    let map = vm_of(rt).state(&FUNCTIONS);
    if map.is_unbound() || Gc::<Function>::exact(ctor).is_none() {
        return Ok(None);
    }
    let Some(record) = weak_collections::get(rt, map, ctor)? else { return Ok(None) };
    crate::scratch::rooted(vm_of(rt), 3, |vm, roots| {
        let rt = &mut vm.rt;
        roots.set(0, record);
        let key = rt.name(objects::Name::Prototype);
        let proto = match attribute::getattr_opt(rt, ctor, key)? {
            Some(proto) if super::is_js_object(proto) => proto,
            Some(_) => vm_of(rt).state(&super::JS_OBJECT_PROTO_KEY),
            None => super::materialize_function_prototype(rt, ctor)?,
        };
        roots.set(1, proto);
        let this = new_proto_dict_rt(rt, proto)?;
        roots.set(2, this);
        let result = (hooks.construct)(rt, record, this, ctor, args)?;
        Ok(Some(js_new_result(this, result)))
    })
}

static NATIVE_FUNCTIONS: &[MethodDef] = &[
    // Runs addon code (`dlopen`, the module's init): no fast-call signature.
    MethodDef::method("loadAddon", NativeFn::Positional { min: 3, max: 3, f: load_addon }),
    // Reads a process-global flag only; called once per `dlopen`, so it is not worth a
    // typed entry.
    MethodDef::method("addonsDisabled", NativeFn::Positional { min: 0, max: 0, f: addons_disabled_native }),
];

/// The natives of `internal:napi-natives`.
///
/// # Errors
/// Allocation failures.
pub(super) fn natives(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&NATIVES);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let value = dict::new(&mut vm.rt)?;
    let storage = Gc::<Dict>::exact(value).expect("fresh dict");
    add_natives(&mut vm.rt, storage, NATIVE_FUNCTIONS)?;
    vm.set_state(&NATIVES, value);
    Ok(value)
}

/// `loadAddon(module, filename, flags)`, `process.dlopen` after its argument checks.
fn load_addon(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let module = arg(args, 0);
    let Some(filename) = Gc::<Str>::exact(arg(args, 1)).map(rust_text) else {
        return Err(type_error(rt, "dlopen requires a non-empty string as the second argument"));
    };
    let flags = ops_helpers::number_of(arg(args, 2)).map_or(1, |f| f as i32);
    let vm = vm_of(rt);
    let Some(hooks) = napi_hooks() else {
        let failure = helper(vm, "codedFailure")?;
        let code = super::new_str(&mut vm.rt, "ERR_DLOPEN_FAILED")?;
        let message = super::new_str(&mut vm.rt, &format!("Cannot load native addon {filename}: Node-API is not available in this build"))?;
        let error = call(&mut vm.rt, failure, Value::UNDEFINED, &[code, message])?;
        return Err(throw(&mut vm.rt, error));
    };
    (hooks.load_addon)(vm, module, &filename, flags)?;
    Ok(Value::UNDEFINED)
}

fn addons_disabled_native(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(addons_disabled()))
}
