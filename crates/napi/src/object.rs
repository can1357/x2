//! Objects, properties, arrays, functions and classes.
//!
//! A function made from a C callback (`napi_create_function`, `napi_define_class`, a
//! property's method, getter or setter) is a JS function from `internal:napi`'s
//! `makeFunction` (whose positional calls the runtime runs through [`call_hook`] without
//! entering it): it passes its receiver and arguments to the native trampoline with its
//! [`Callback`] record, so it binds `this` like any JS function, holds properties, has a
//! `prototype` and inherits `Function.prototype`. `new` on it reaches the runtime's construct
//! hook ([`construct_hook`]), which passes `new.target`.

use core::ffi::{c_char, c_void};
use core::slice;

use abi::Value;
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::typeobj::Type;
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, descr, typeops};
use vm::js_runtime::napi_api;

use crate::env::{Env, Root, check_arg, env_not_in_gc, invoke, js, napi_callback, napi_env, napi_status, napi_value, preamble, value};
use crate::status;
use crate::value::{AUTO_LENGTH, c_bytes, is_object, string_from_utf8};

/// `napi_property_attributes` bits.
pub(crate) mod attributes {
    pub const WRITABLE: u32 = 1;
    pub const ENUMERABLE: u32 = 1 << 1;
    pub const CONFIGURABLE: u32 = 1 << 2;
    pub const STATIC: u32 = 1 << 10;
}

/// `napi_property_descriptor`.
#[repr(C)]
pub struct PropertyDescriptor {
    utf8name: *const c_char,
    name: napi_value,
    method: napi_callback,
    getter: napi_callback,
    setter: napi_callback,
    value: napi_value,
    attributes: u32,
    data: *mut c_void,
}

/// The C side of a function: its env, callback and data.
pub(crate) struct Callback {
    env: napi_env,
    cb: unsafe extern "C" fn(napi_env, crate::env::napi_callback_info) -> napi_value,
    data: *mut c_void,
}

// SAFETY: no GC edges; dropping frees nothing.
unsafe impl NativeObject for Callback {}

/// Calls the export `name` of `internal:napi`.
pub(crate) fn helper_call(env: &Env, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let function = napi_api::helper(env.vm(), name)?;
    napi_api::call(env.rt(), function, Value::UNDEFINED, args)
}

/// A static type for the thread's native records (`module` `napi`), made once.
pub(crate) fn record_type(
    thread: &mut crate::env::NapiThread,
    root: Root,
    name: &'static str,
    methods: &'static [MethodDef],
) -> PyResult<Gc<Type>> {
    if let Some(ty) = Gc::<Type>::downcast(thread.root(root)) {
        return Ok(ty);
    }
    let rt = &mut thread.vm().rt;
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name,
            module: "napi",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods,
        },
        &[],
    )?;
    thread.set_root(root, ty.value(&thread.vm().rt));
    Ok(ty)
}

// The C callback may allocate, throw and reenter the VM. CALLBACKS makes a
// root trace publish its frame; inlined callers keep the interpreter path.
static TRAMPOLINE: MethodDef = MethodDef::method("napiCall", NativeFn::Positional { min: 3, max: 3, f: trampoline })
    .with_sig(&objects::NativeSig {
        entry: trampoline_entry as *const (),
        thread: true,
        args: &[objects::SigArg::Value; 3],
        ret: objects::SigRet::Value,
        effects: objects::SigEffects::CALLBACKS.union(objects::SigEffects::THROWS),
    });

/// # Safety
/// `th` is the running thread with the callback-visible frame published. The
/// arguments are live JS values, validated by the ordinary trampoline.
unsafe extern "C" fn trampoline_entry(th: *mut abi::Thread, record: Value, this: Value, list: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    objects::to_abi(trampoline(rt, Value::NONE, &[record, this, list]))
}

/// `napiCall(record, this, args)`: runs the C callback of `record` (the body of
/// `makeFunction`'s wrapper, for calls [`call_hook`] does not take).
fn trampoline(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (record, this, list) = (args[0], args[1], args[2]);
    let Some(list) = Gc::<List>::exact(list) else {
        return Err(rt.raise(objects::Exc::TypeError, "Node-API arguments must be an array"));
    };
    // SAFETY: the list is rooted by the caller's frame and not resized before `invoke` copies
    // it into handles.
    call_hook(rt, record, this, unsafe { list::items_slice(&list) })
}

/// [`vm::js_runtime::NapiHooks::call`]: a call of a Node-API function, its receiver `this`
/// and arguments `args` rooted by the caller.
pub(crate) fn call_hook(rt: &mut Rt, record: Value, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(callback) = native::get::<Callback>(&record) else {
        return Err(rt.raise(objects::Exc::TypeError, "not a Node-API function record"));
    };
    // SAFETY: the record's env outlives every function made with it.
    let env = unsafe { &mut *callback.env };
    let (cb, data) = (callback.cb, callback.data);
    // As V8 calls API functions: a sloppy-mode receiver (`globalThis` for `undefined` and
    // `null`, primitives boxed).
    let this = if this.is_undefined() || this.is_none() {
        napi_api::global(env.vm())?
    } else if is_object(rt, this) {
        this
    } else {
        helper_call(env, "toObject", &[this])?
    };
    invoke(env, cb, data, this, args, None)
}

/// [`vm::js_runtime::NapiHooks::construct`]: `new` on a Node-API function.
pub(crate) fn construct_hook(rt: &mut Rt, record: Value, this: Value, new_target: Value, args: &[Value]) -> PyResult<Value> {
    let Some(callback) = native::get::<Callback>(&record) else {
        return Err(rt.raise(objects::Exc::TypeError, "not a Node-API function record"));
    };
    // SAFETY: as in `trampoline`.
    let env = unsafe { &mut *callback.env };
    invoke(env, callback.cb, callback.data, this, args, Some(new_target))
}

/// A JS function running `cb` with `data`, named `name`.
pub(crate) fn new_function(
    env: &mut Env,
    name: Value,
    cb: unsafe extern "C" fn(napi_env, crate::env::napi_callback_info) -> napi_value,
    data: *mut c_void,
) -> PyResult<Value> {
    let thread = env.thread();
    let mut make = thread.root(Root::MakeFunction);
    if make.is_undefined() {
        make = napi_api::helper(env.vm(), "makeFunction")?;
        thread.set_root(Root::MakeFunction, make);
    }
    let mut call = thread.root(Root::Trampoline);
    if call.is_undefined() {
        call = descr::new_native_function(env.rt(), &TRAMPOLINE, Value::NONE)?;
        thread.set_root(Root::Trampoline, call);
    }
    let ty = record_type(env.thread(), Root::CallbackType, "Callback", &[])?;
    let record = native::alloc(env.rt(), ty, Callback { env: core::ptr::from_mut(env), cb, data })?;
    let record_handle = env.push(record);
    let function = napi_api::call(env.rt(), make, Value::UNDEFINED, &[call, record, name])?;
    env.push(function);
    // SAFETY: a live handle.
    napi_api::register_function(env.vm(), function, unsafe { *record_handle })?;
    Ok(function)
}

/// The name of a C function argument (`""` for null).
///
/// # Safety
/// `utf8name` is readable for `length` bytes (or NUL-terminated for `NAPI_AUTO_LENGTH`).
unsafe fn function_name(env: &mut Env, utf8name: *const c_char, length: usize) -> Result<Value, napi_status> {
    if utf8name.is_null() {
        return env.status(objects::string::from_str(env.rt(), ""));
    }
    // SAFETY: caller contract.
    let Some(bytes) = (unsafe { c_bytes(utf8name, length) }) else { return Err(env.set(status::INVALID_ARG)) };
    env.status(string_from_utf8(env.rt(), bytes))
}

/// `napi_create_function`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_function(
    env: napi_env,
    utf8name: *const c_char,
    length: usize,
    cb: napi_callback,
    data: *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let Some(cb) = cb else { return env.set(status::INVALID_ARG) };
    // SAFETY: caller contract.
    let name = match unsafe { function_name(env, utf8name, length) } {
        Ok(name) => name,
        Err(code) => return code,
    };
    let function = js!(env, new_function(env, name, cb, data));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, function) };
    env.ok()
}

/// The values of `argc` handles at `argv`.
///
/// # Safety
/// `argv` is readable for `argc` live handles.
unsafe fn handle_values(argv: *const napi_value, argc: usize) -> Option<Vec<Value>> {
    if argc == 0 {
        return Some(Vec::new());
    }
    // SAFETY: caller contract.
    let handles = unsafe { slice::from_raw_parts(argv, argc) };
    handles
        .iter()
        // SAFETY: live handles.
        .map(|handle| (!handle.is_null()).then(|| unsafe { **handle }))
        .collect()
}

/// `napi_call_function`: `func.call(recv, ...argv)`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_call_function(
    env: napi_env,
    recv: napi_value,
    func: napi_value,
    argc: usize,
    argv: *const napi_value,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, recv);
    if argc > 0 {
        check_arg!(env, argv);
    }
    let func = value!(env, func);
    // SAFETY: a live handle.
    let recv = unsafe { *recv };
    if napi_api::js_type(env.rt(), func) != napi_api::JsType::Function {
        return env.set(status::FUNCTION_EXPECTED);
    }
    // SAFETY: caller contract.
    let Some(args) = (unsafe { handle_values(argv, argc) }) else { return env.set(status::INVALID_ARG) };
    let value = js!(env, napi_api::call(env.rt(), func, recv, &args));
    if !result.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { env.put(result, value) };
    }
    env.ok()
}

/// `napi_new_instance`: `new cons(...argv)`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_new_instance(
    env: napi_env,
    cons: napi_value,
    argc: usize,
    argv: *const napi_value,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    if argc > 0 {
        check_arg!(env, argv);
    }
    check_arg!(env, result);
    let cons = value!(env, cons);
    if napi_api::js_type(env.rt(), cons) != napi_api::JsType::Function {
        return env.set(status::FUNCTION_EXPECTED);
    }
    // SAFETY: caller contract.
    let Some(args) = (unsafe { handle_values(argv, argc) }) else { return env.set(status::INVALID_ARG) };
    let value = js!(env, napi_api::construct(env.rt(), cons, &args));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, value) };
    env.ok()
}

/// `napi_instanceof`: `object instanceof constructor` (a non-function constructor throws
/// `TypeError` `ERR_NAPI_CONS_FUNCTION` and is `napi_function_expected`).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_instanceof(
    env: napi_env,
    object: napi_value,
    constructor: napi_value,
    result: *mut bool,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, object, result);
    // SAFETY: valid out-pointer.
    unsafe { *result = false };
    let ctor = value!(env, constructor);
    // SAFETY: a live handle.
    let object = unsafe { *object };
    if napi_api::js_type(env.rt(), ctor) != napi_api::JsType::Function {
        let error = js!(
            env,
            crate::error::make_error(env, crate::error::Kind::Type, "Constructor must be a function", Some("ERR_NAPI_CONS_FUNCTION"))
        );
        env.set_pending(error);
        return env.set(status::FUNCTION_EXPECTED);
    }
    let found = js!(env, napi_api::instance_of(env.rt(), object, ctor));
    // SAFETY: valid out-pointer.
    unsafe { *result = found };
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Objects and properties.
// ---------------------------------------------------------------------------------------

/// `napi_create_object`: `{}`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_object(env: napi_env, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let object = js!(env, napi_api::new_object(env.rt()));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, object) };
    env.ok()
}

/// `node_api_create_object_with_properties`: an object inheriting `prototype_or_null`
/// (`Object.prototype` when null) with the given own properties.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_object_with_properties(
    env: napi_env,
    prototype_or_null: napi_value,
    property_names: *const napi_value,
    property_values: *const napi_value,
    property_count: usize,
    result: *mut napi_value,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    if property_count > 0 {
        check_arg!(env, property_names, property_values);
    }
    let prototype = if prototype_or_null.is_null() {
        let object = js!(env, napi_api::new_object(env.rt()));
        js!(env, helper_call(env, "getPrototype", &[object]))
    } else {
        // SAFETY: a live handle.
        let prototype = unsafe { *prototype_or_null };
        if !prototype.is_none() && !is_object(env.rt(), prototype) {
            return env.set(status::INVALID_ARG);
        }
        prototype
    };
    // SAFETY: caller contract.
    let (Some(names), Some(values)) = (unsafe { handle_values(property_names, property_count) }, unsafe {
        handle_values(property_values, property_count)
    }) else {
        return env.set(status::INVALID_ARG);
    };
    for name in &names {
        if !name.is_str() && !napi_api::is_symbol(env.rt(), *name) {
            return env.set(status::NAME_EXPECTED);
        }
    }
    let names = js!(env, list::from_slice(env.rt(), &names));
    env.push(names);
    let values = js!(env, list::from_slice(env.rt(), &values));
    env.push(values);
    let object = js!(env, helper_call(env, "objectWithProperties", &[prototype, names, values]));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, object) };
    env.ok()
}

/// `ToObject` of a handle for the property functions: objects as they are, primitives boxed;
/// `napi_object_expected` for `null` and `undefined`.
fn to_object(env: &mut Env, handle: napi_value) -> Result<Value, napi_status> {
    if handle.is_null() {
        return Err(env.set(status::INVALID_ARG));
    }
    // SAFETY: a live handle.
    let value = unsafe { *handle };
    if is_object(env.rt(), value) {
        return Ok(value);
    }
    if value.is_none() || value.is_undefined() {
        return Err(env.set(status::OBJECT_EXPECTED));
    }
    match helper_call(env, "toObject", &[value]) {
        Ok(object) => {
            env.push(object);
            Ok(object)
        }
        Err(_) => Err(env.caught()),
    }
}

/// [`to_object`] in a function returning `napi_status`.
macro_rules! object {
    ($env:expr, $handle:expr) => {
        match to_object($env, $handle) {
            Ok(object) => object,
            Err(code) => return code,
        }
    };
}

/// A string key from a C name, or the status to return.
///
/// # Safety
/// `utf8name` is null or NUL-terminated.
unsafe fn named_key(env: &mut Env, utf8name: *const c_char) -> Result<Value, napi_status> {
    if utf8name.is_null() {
        return Err(env.set(status::INVALID_ARG));
    }
    // SAFETY: caller contract.
    let bytes = unsafe { c_bytes(utf8name, AUTO_LENGTH) }.unwrap_or_default();
    let key = env.status(string_from_utf8(env.rt(), bytes))?;
    env.push(key);
    Ok(key)
}

/// [`named_key`] in a function returning `napi_status`.
macro_rules! named_key {
    ($env:expr, $name:expr) => {
        // SAFETY: caller contract.
        match unsafe { named_key($env, $name) } {
            Ok(key) => key,
            Err(code) => return code,
        }
    };
}

/// `napi_set_property`: `object[key] = value`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_property(env: napi_env, object: napi_value, key: napi_value, value: napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, key, value);
    let object = object!(env, object);
    // SAFETY: live handles.
    let (key, value) = unsafe { (*key, *value) };
    js!(env, napi_api::set(env.rt(), object, key, value));
    env.ok()
}

/// `napi_has_property`: `key in object`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_property(env: napi_env, object: napi_value, key: napi_value, result: *mut bool) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, key, result);
    let object = object!(env, object);
    // SAFETY: a live handle.
    let key = unsafe { *key };
    let found = js!(env, napi_api::has(env.rt(), object, key));
    // SAFETY: valid out-pointer.
    unsafe { *result = found };
    env.ok()
}

/// `napi_get_property`: `object[key]`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_property(env: napi_env, object: napi_value, key: napi_value, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, key, result);
    let object = object!(env, object);
    // SAFETY: a live handle.
    let key = unsafe { *key };
    let value = js!(env, napi_api::get(env.rt(), object, key));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, value) };
    env.ok()
}

/// `napi_delete_property`: `delete object[key]`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_property(env: napi_env, object: napi_value, key: napi_value, result: *mut bool) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, key);
    let object = object!(env, object);
    // SAFETY: a live handle.
    let key = unsafe { *key };
    let deleted = js!(env, napi_api::delete(env.rt(), object, key));
    if !result.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *result = deleted };
    }
    env.ok()
}

/// `napi_has_own_property`: `key` (a string or symbol) is an own property.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_own_property(env: napi_env, object: napi_value, key: napi_value, result: *mut bool) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, key, result);
    let object = object!(env, object);
    // SAFETY: a live handle.
    let key = unsafe { *key };
    if !key.is_str() && !napi_api::is_symbol(env.rt(), key) {
        return env.set(status::NAME_EXPECTED);
    }
    let found = js!(env, helper_call(env, "hasOwn", &[object, key]));
    // SAFETY: valid out-pointer.
    unsafe { *result = found == Value::TRUE };
    env.ok()
}

/// `napi_set_named_property`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_named_property(env: napi_env, object: napi_value, utf8name: *const c_char, value: napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, value);
    let object = object!(env, object);
    let key = named_key!(env, utf8name);
    // SAFETY: a live handle.
    let value = unsafe { *value };
    js!(env, napi_api::set(env.rt(), object, key, value));
    env.ok()
}

/// `napi_has_named_property`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_named_property(env: napi_env, object: napi_value, utf8name: *const c_char, result: *mut bool) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let object = object!(env, object);
    let key = named_key!(env, utf8name);
    let found = js!(env, napi_api::has(env.rt(), object, key));
    // SAFETY: valid out-pointer.
    unsafe { *result = found };
    env.ok()
}

/// `napi_get_named_property`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_named_property(
    env: napi_env,
    object: napi_value,
    utf8name: *const c_char,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let object = object!(env, object);
    let key = named_key!(env, utf8name);
    let value = js!(env, napi_api::get(env.rt(), object, key));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, value) };
    env.ok()
}

/// `napi_set_element`: `object[index] = value`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_element(env: napi_env, object: napi_value, index: u32, value: napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, value);
    let object = object!(env, object);
    // SAFETY: a live handle.
    let value = unsafe { *value };
    js!(env, napi_api::set(env.rt(), object, napi_api::integer(i64::from(index)), value));
    env.ok()
}

/// `napi_has_element`: `index in object`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_element(env: napi_env, object: napi_value, index: u32, result: *mut bool) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let object = object!(env, object);
    let found = js!(env, napi_api::has(env.rt(), object, napi_api::integer(i64::from(index))));
    // SAFETY: valid out-pointer.
    unsafe { *result = found };
    env.ok()
}

/// `napi_get_element`: `object[index]`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_element(env: napi_env, object: napi_value, index: u32, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let object = object!(env, object);
    let value = js!(env, napi_api::get(env.rt(), object, napi_api::integer(i64::from(index))));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, value) };
    env.ok()
}

/// `napi_delete_element`: `delete object[index]`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_element(env: napi_env, object: napi_value, index: u32, result: *mut bool) -> napi_status {
    let env = preamble!(env);
    let object = object!(env, object);
    let deleted = js!(env, napi_api::delete(env.rt(), object, napi_api::integer(i64::from(index))));
    if !result.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *result = deleted };
    }
    env.ok()
}

/// The key of a property descriptor: its UTF-8 name, else its `name` (a string or symbol).
fn descriptor_key(env: &mut Env, property: &PropertyDescriptor) -> Result<Value, napi_status> {
    if !property.utf8name.is_null() {
        // SAFETY: a NUL-terminated name.
        return unsafe { named_key(env, property.utf8name) };
    }
    if property.name.is_null() {
        return Err(env.set(status::NAME_EXPECTED));
    }
    // SAFETY: a live handle.
    let name = unsafe { *property.name };
    if !name.is_str() && !napi_api::is_symbol(env.rt(), name) {
        return Err(env.set(status::NAME_EXPECTED));
    }
    Ok(name)
}

/// Defines `property` on `target` (Node's `napi_define_properties` rules: accessors from
/// the getter and setter, else a method function, else the value).
fn define_property(env: &mut Env, target: Value, property: &PropertyDescriptor) -> Result<(), napi_status> {
    let key = descriptor_key(env, property)?;
    let name = if key.is_str() { key } else { env.status(objects::string::from_str(env.rt(), ""))? };
    let function = |env: &mut Env, cb: napi_callback| -> Result<Value, napi_status> {
        match cb {
            Some(cb) => {
                let made = new_function(env, name, cb, property.data);
                let function = env.status(made)?;
                env.push(function);
                Ok(function)
            }
            None => Ok(Value::UNDEFINED),
        }
    };
    let (value, getter, setter) = if property.getter.is_some() || property.setter.is_some() {
        let getter = function(env, property.getter)?;
        let setter = function(env, property.setter)?;
        (Value::UNDEFINED, getter, setter)
    } else if property.method.is_some() {
        (function(env, property.method)?, Value::UNDEFINED, Value::UNDEFINED)
    } else {
        if property.value.is_null() {
            return Err(env.set(status::INVALID_ARG));
        }
        // SAFETY: a live handle.
        (unsafe { *property.value }, Value::UNDEFINED, Value::UNDEFINED)
    };
    let thread = env.thread();
    let mut define = thread.root(Root::DefineProperty);
    if define.is_undefined() {
        define = env.status(napi_api::helper(env.vm(), "defineProperty"))?;
        thread.set_root(Root::DefineProperty, define);
    }
    let flags = napi_api::integer(i64::from(
        property.attributes & (attributes::WRITABLE | attributes::ENUMERABLE | attributes::CONFIGURABLE),
    ));
    env.status(napi_api::call(env.rt(), define, Value::UNDEFINED, &[target, key, value, getter, setter, flags]))?;
    Ok(())
}

/// The descriptors of a C array.
///
/// # Safety
/// `properties` is readable for `count` descriptors when `count > 0`.
unsafe fn descriptors<'a>(properties: *const PropertyDescriptor, count: usize) -> &'a [PropertyDescriptor] {
    if count == 0 {
        &[]
    } else {
        // SAFETY: caller contract.
        unsafe { slice::from_raw_parts(properties, count) }
    }
}

/// `napi_define_properties`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_define_properties(
    env: napi_env,
    object: napi_value,
    property_count: usize,
    properties: *const PropertyDescriptor,
) -> napi_status {
    let env = preamble!(env);
    if property_count > 0 {
        check_arg!(env, properties);
    }
    let object = value!(env, object);
    if !is_object(env.rt(), object) {
        return env.set(status::OBJECT_EXPECTED);
    }
    // SAFETY: caller contract.
    for property in unsafe { descriptors(properties, property_count) } {
        if let Err(code) = define_property(env, object, property) {
            return code;
        }
    }
    env.ok()
}

/// `napi_define_class`: a constructor function running `constructor`, with the static
/// properties on it and the others on its `prototype`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_define_class(
    env: napi_env,
    utf8name: *const c_char,
    length: usize,
    constructor: napi_callback,
    data: *mut c_void,
    property_count: usize,
    properties: *const PropertyDescriptor,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let Some(constructor) = constructor else { return env.set(status::INVALID_ARG) };
    if property_count > 0 {
        check_arg!(env, properties);
    }
    // SAFETY: caller contract.
    let name = match unsafe { function_name(env, utf8name, length) } {
        Ok(name) => name,
        Err(code) => return code,
    };
    let class = js!(env, new_function(env, name, constructor, data));
    let prototype_key = js!(env, objects::string::from_str(env.rt(), "prototype"));
    let prototype = js!(env, napi_api::get(env.rt(), class, prototype_key));
    env.push(prototype);
    // SAFETY: caller contract.
    for property in unsafe { descriptors(properties, property_count) } {
        let target = if property.attributes & attributes::STATIC != 0 { class } else { prototype };
        if let Err(code) = define_property(env, target, property) {
            return code;
        }
    }
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, class) };
    env.ok()
}

/// `napi_get_prototype`: `Object.getPrototypeOf(object)`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_prototype(env: napi_env, object: napi_value, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let object = object!(env, object);
    let prototype = js!(env, helper_call(env, "getPrototype", &[object]));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, prototype) };
    env.ok()
}

/// `node_api_set_prototype`: `Object.setPrototypeOf(object, value)`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_set_prototype(env: napi_env, object: napi_value, value: napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, value);
    let object = object!(env, object);
    // SAFETY: a live handle.
    let prototype = unsafe { *value };
    js!(env, helper_call(env, "setPrototype", &[object, prototype]));
    env.ok()
}

/// `napi_get_property_names`: the enumerable string keys, own and inherited, as for-in sees
/// them (indices as strings).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_property_names(env: napi_env, object: napi_value, result: *mut napi_value) -> napi_status {
    // `napi_key_include_prototypes`, `napi_key_enumerable | napi_key_skip_symbols`,
    // `napi_key_numbers_to_strings`.
    // SAFETY: same contract.
    unsafe { napi_get_all_property_names(env, object, 0, 2 | 16, 1, result) }
}

/// `napi_get_all_property_names`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_all_property_names(
    env: napi_env,
    object: napi_value,
    key_mode: i32,
    key_filter: i32,
    key_conversion: i32,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let object = object!(env, object);
    if !(0..=1).contains(&key_mode) || !(0..=1).contains(&key_conversion) {
        return env.set(status::INVALID_ARG);
    }
    let names = js!(
        env,
        helper_call(env, "propertyNames", &[
            object,
            Value::from_bool(key_mode == 1),
            napi_api::integer(i64::from(key_filter)),
            Value::from_bool(key_conversion == 1),
        ])
    );
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, names) };
    env.ok()
}

/// `napi_object_freeze`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_object_freeze(env: napi_env, object: napi_value) -> napi_status {
    let env = preamble!(env);
    let object = object!(env, object);
    js!(env, helper_call(env, "freeze", &[object]));
    env.ok()
}

/// `napi_object_seal`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_object_seal(env: napi_env, object: napi_value) -> napi_status {
    let env = preamble!(env);
    let object = object!(env, object);
    js!(env, helper_call(env, "seal", &[object]));
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Arrays.
// ---------------------------------------------------------------------------------------

/// `napi_create_array`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_array(env: napi_env, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let array = js!(env, napi_api::new_array(env.rt(), 0));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, array) };
    env.ok()
}

/// `napi_create_array_with_length`: `new Array(length)` (holes).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_array_with_length(env: napi_env, length: usize, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    // V8 takes an `int`: larger lengths make an empty array.
    let length = if length > i32::MAX as usize { 0 } else { length };
    let array = js!(env, napi_api::new_array(env.rt(), length));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, array) };
    env.ok()
}

/// `napi_is_array`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_array(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { *result = napi_api::is_array(env.rt(), value) };
    env.ok()
}

/// `napi_get_array_length`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_array_length(env: napi_env, value: napi_value, result: *mut u32) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    let length = match napi_api::array_length(value) {
        Some(length) => length,
        None if napi_api::is_array(env.rt(), value) => {
            let key = js!(env, objects::string::from_str(env.rt(), "length"));
            let length = js!(env, napi_api::get(env.rt(), value, key));
            js!(env, napi_api::to_number(env.rt(), length)) as usize
        }
        None => return env.set(status::ARRAY_EXPECTED),
    };
    // SAFETY: valid out-pointer.
    unsafe { *result = length as u32 };
    env.ok()
}
