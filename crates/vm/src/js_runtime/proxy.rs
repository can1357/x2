//! JS `Proxy` and `Reflect`, and the object internal methods both run on.
//!
//! A proxy is a native object holding its target and handler (`null` once revoked). One
//! with a callable target has a type with a `Call` slot, so `typeof` reports `"function"` and
//! a call reaches its `apply` trap; the other type has none. Neither type has attributes,
//! a `__dict__` or a shape the property caches can learn, so every JS property operation on
//! a proxy reaches the slow paths, which dispatch here with one native type test. Python
//! sees an opaque object: nothing is added to Python types or builtins.
//!
//! The internal methods (`get_prototype_of`, `set`, `own_keys`, …) take any value: a proxy
//! runs its trap and checks the invariants of ES2024 §10.5, and anything else takes the
//! runtime's ordinary semantics. `Reflect` calls them directly; the operators, `Object.*`
//! and `for … in` reach them through their proxy hooks.

use core::cell::Cell;

use abi::{Value, rooted};
use compiler::CodeFlags;
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::tuple::{self, Tuple};
use objects::typeobj::Type;
use objects::{BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, descr, mro, typeops};

use super::ops_helpers::{get_prop, has_property, js_to_number, js_truthy};
use super::modules;
use super::properties::{self, Descriptor, Outcome, Property};
use super::{
    JS_OBJECT_PROTO_KEY, JsNewPlan, add_natives, arg, call_this, int_value, is_callable,
    is_js_object, name, new_proto_dict_rt, put, registered, state_rt, symbols,
    type_error, vm_of,
};
use crate::function::Function;
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;

/// Proxies of non-callable targets.
static PROXY_TYPE: TypeKey = TypeKey::new("js.Proxy");
/// Proxies of callable targets: the same payload, with a `Call` slot.
static CALLABLE_PROXY_TYPE: TypeKey = TypeKey::new("js.Proxy.callable");
/// The global `Proxy` constructor.
static CONSTRUCTOR_TYPE: TypeKey = TypeKey::new("js.Proxy.constructor");
/// The `internal:types` natives.
static TYPES_MODULE: StateKey = StateKey::new("js.library.types");

/// The target and handler of a proxy; both `None` once it is revoked.
struct ProxyData {
    target: Cell<Value>,
    handler: Cell<Value>,
}

// SAFETY: both edges are traced; revocation stores only immediates; dropping frees nothing.
unsafe impl NativeObject for ProxyData {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.target.get());
        tracer.value(self.handler.get());
    }
}

/// Whether `value` has exotic internal methods, which the runtime's hooks dispatch here: a
/// proxy (revoked or not), or a module namespace or `import.meta` object
/// ([`super::modules`]). Never runs code.
pub(crate) fn is_proxy(_: &Rt, value: Value) -> bool {
    value.is_obj() && (native::get::<ProxyData>(&value).is_some() || modules::is_exotic(value))
}

/// Whether `value` is a JS `Proxy` (revoked or not).
pub(super) fn is_real_proxy(value: Value) -> bool {
    value.is_obj() && native::get::<ProxyData>(&value).is_some()
}

/// The target and handler of the live proxy `proxy`, guarding recursive forwarding and
/// traps. A revoked proxy raises `TypeError`.
fn parts(rt: &mut Rt, proxy: Value, operation: &str) -> PyResult<(Value, Value)> {
    let data = native::get::<ProxyData>(&proxy).expect("a proxy");
    let (target, handler) = (data.target.get(), data.handler.get());
    if handler.is_none() {
        return Err(type_error(
            rt,
            format_args!("Cannot perform '{operation}' on a proxy that has been revoked"),
        ));
    }
    super::check_native_stack(rt)?;
    Ok((target, handler))
}

/// `GetMethod(handler, name)`: the trap, or `None` when absent (`undefined` or `null`).
fn trap(rt: &mut Rt, handler: Value, trap_name: &'static str) -> PyResult<Option<Value>> {
    let key = name(rt, trap_name)?;
    let trap = get_prop(rt, handler, key)?;
    if trap.is_undefined() || trap.is_none() {
        return Ok(None);
    }
    if !is_callable(rt, trap) {
        return Err(type_error(rt, format_args!("'{trap_name}' on proxy: trap is not a function")));
    }
    Ok(Some(trap))
}

/// A short rendering of a property key for invariant errors.
fn shown(key: Value) -> String {
    Gc::<objects::string::Str>::exact(key).map_or_else(|| "Symbol()".to_owned(), super::rust_text)
}

// ---------------------------------------------------------------------------------------
// Installation.
// ---------------------------------------------------------------------------------------

static PROXY_METHODS: &[MethodDef] = &[];
static CALLABLE_PROXY_METHODS: &[MethodDef] = &[MethodDef::method(
    "__call__",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: call_slot },
)];
static CONSTRUCTOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: constructor_call }),
    MethodDef::static_method(
        "revocable",
        NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: revocable },
    ),
];
static REVOKE: MethodDef = MethodDef::method(
    "",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: revoke },
);
static BOUND_CALL: MethodDef = MethodDef::method(
    "bound",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: bound_call },
);

/// A native function of a namespace: no receiver, any number of arguments.
const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

pub(super) static REFLECT_FUNCTIONS: &[MethodDef] = &[
    function("apply", reflect_apply).with_js_length(3).as_intrinsic(objects::Intrinsic::JsFunctionApply),
    function("construct", reflect_construct).with_js_length(2),
    function("defineProperty", reflect_define_property).with_js_length(3),
    function("deleteProperty", reflect_delete_property).with_js_length(2),
    function("get", reflect_get).with_js_length(2),
    function("getOwnPropertyDescriptor", reflect_get_own_property_descriptor).with_js_length(2),
    function("getPrototypeOf", reflect_get_prototype_of).with_js_length(1),
    function("has", reflect_has).with_js_length(2),
    function("isExtensible", reflect_is_extensible).with_js_length(1),
    function("ownKeys", reflect_own_keys).with_js_length(1)
        .as_intrinsic(objects::Intrinsic::JsOwnKeys).with_sig(&super::globals::OWN_KEYS_SIG),
    function("preventExtensions", reflect_prevent_extensions).with_js_length(1),
    function("set", reflect_set).with_js_length(3),
    function("setPrototypeOf", reflect_set_prototype_of).with_js_length(2),
];

static INSPECT_DETAILS: &[MethodDef] = &[
    function("previewEntries", types_preview_entries),
    function("promiseDetails", types_promise_details),
];

/// Creates the proxy types, the `Proxy` constructor and the `Reflect` namespace, and adds
/// both to the JS globals. Runs after the well-known symbols exist.
///
/// # Errors
/// Propagates type-creation and allocation failures.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let base = rt.ty(BuiltinType::Object);
    for (key, type_name, layout, methods) in [
        (&PROXY_TYPE, "Proxy", native::layout(0), PROXY_METHODS),
        (&CALLABLE_PROXY_TYPE, "Proxy", native::layout(0), CALLABLE_PROXY_METHODS),
        (&CONSTRUCTOR_TYPE, "Proxy", base.layout(), CONSTRUCTOR_METHODS),
    ] {
        let ty = typeops::new_static_type(
            rt,
            &typeops::StaticTypeSpec {
                name: type_name,
                module: "js",
                doc: None,
                layout,
                flags: TypeFlags::NONE,
                methods,
            },
            &[base],
        )?;
        vm_of(rt).register_type(key, ty);
    }
    let constructor = registered(rt, &CONSTRUCTOR_TYPE)?.value(rt);
    put(rt, globals, "Proxy", constructor)?;
    super::apply::install(rt)?;
    let reflect = dict::new(rt)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, reflect);
        let namespace = Gc::<Dict>::exact(reflect).expect("fresh dict");
        add_natives(rt, namespace, REFLECT_FUNCTIONS)?;
        properties::hide_entries(rt, namespace)?;
        // `Reflect[Symbol.toStringTag]` comes with the other namespaces' (`layouts`).
        put(rt, globals, "Reflect", reflect)
    })
}

/// The `internal:types` predicates and inspector hooks. Brand checks do not run JS;
/// `previewEntries` and `promiseDetails` read internal state without consuming it.
///
/// # Errors
/// Propagates allocation failures.
pub(super) fn types_module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&TYPES_MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    rooted(vm, 1, |vm, roots| {
        let value = dict::new(&mut vm.rt)?;
        roots.set(0, value);
        let exports = Gc::<Dict>::exact(value).expect("fresh dict");
        add_natives(&mut vm.rt, exports, super::type_checks::PREDICATES)?;
        add_natives(&mut vm.rt, exports, INSPECT_DETAILS)?;
        vm.set_state(&TYPES_MODULE, value);
        Ok(value)
    })
}

fn types_preview_entries(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(super::collections::preview_entries(rt, arg(args, 0))?.unwrap_or(Value::UNDEFINED))
}

/// `promiseDetails(p)`: `[state, result]` of a promise (`0` pending with `result`
/// `undefined`, `1` fulfilled, `2` rejected) without marking a rejection handled (Node's
/// `getPromiseDetails`); `undefined` for any other value.
fn types_promise_details(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let p = arg(args, 0);
    if !super::promise::is_promise(rt, p) {
        return Ok(Value::UNDEFINED);
    }
    let (code, result) = match super::promise::state(rt, p) {
        super::promise::PromiseState::Pending => (0, Value::UNDEFINED),
        super::promise::PromiseState::Fulfilled => (1, super::promise::result(rt, p)),
        super::promise::PromiseState::Rejected => (2, super::promise::result(rt, p)),
    };
    list::from_slice(rt, &[int_value(code), result])
}

// ---------------------------------------------------------------------------------------
// Creation, revocation, calls.
// ---------------------------------------------------------------------------------------

/// `ProxyCreate(target, handler)`.
///
/// # Errors
/// `TypeError` unless both are objects.
pub(super) fn create(rt: &mut Rt, target: Value, handler: Value) -> PyResult<Value> {
    if !is_js_object(target) || !is_js_object(handler) {
        return Err(type_error(rt, "Cannot create proxy with a non-object as target or handler"));
    }
    let key = if is_callable(rt, target) { &CALLABLE_PROXY_TYPE } else { &PROXY_TYPE };
    let ty = registered(rt, key)?;
    let data = ProxyData { target: Cell::new(target), handler: Cell::new(handler) };
    // SAFETY: both edges are `Value`s held inline in `data`.
    unsafe { native::alloc_direct(rt, ty, data) }
}

/// `Proxy(...)` without `new`.
fn constructor_call(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Err(type_error(rt, "Constructor Proxy requires 'new'"))
}

/// Whether [`new_hook`] constructs `new ctor(...)` (the `Proxy` constructor, a proxy or a
/// bound function).
pub(crate) fn constructs(rt: &Rt, ctor: Value) -> bool {
    is_proxy(rt, ctor) || super::protos::bound_parts(ctor).is_some() || is_proxy_constructor(rt, ctor)
}

/// Whether `ctor` is the `Proxy` constructor, whose `new` only allocates.
pub(crate) fn is_proxy_constructor(rt: &Rt, ctor: Value) -> bool {
    ctor.is_obj() && super::type_rt(rt, &CONSTRUCTOR_TYPE).is_some_and(|ty| ty.value(rt) == ctor)
}

/// `new ctor(...args)` when `ctor` is the `Proxy` constructor or a proxy; `None` for any
/// other constructor.
///
/// # Errors
/// As `ProxyCreate` and a proxy's `[[Construct]]`.
pub(crate) fn new_hook(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Option<Value>> {
    if is_proxy(rt, ctor) || super::protos::bound_parts(ctor).is_some() {
        return construct(rt, ctor, args, ctor).map(Some);
    }
    if is_proxy_constructor(rt, ctor) {
        return create(rt, arg(args, 0), arg(args, 1)).map(Some);
    }
    Ok(None)
}

/// `Proxy.revocable(target, handler)`: `{ proxy, revoke }`.
fn revocable(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let proxy = create(rt, arg(args, 0), arg(args, 1))?;
    rooted(rt, 3, |rt, roots| {
        roots.set(0, proxy);
        let revoke = descr::new_native_function(rt, &REVOKE, proxy)?;
        roots.set(1, revoke);
        let result = dict::new(rt)?;
        roots.set(2, result);
        let storage = Gc::<Dict>::exact(result).expect("fresh dict");
        put(rt, storage, "proxy", proxy)?;
        put(rt, storage, "revoke", revoke)?;
        Ok(result)
    })
}

fn revoke(_: &mut Rt, proxy: Value, _: &[Value]) -> PyResult<Value> {
    if let Some(data) = native::get::<ProxyData>(&proxy) {
        data.target.set(Value::NONE);
        data.handler.set(Value::NONE);
    }
    Ok(Value::UNDEFINED)
}

/// The `Call` slot of a callable proxy: a call without a receiver.
fn call_slot(rt: &mut Rt, proxy: Value, args: &[Value]) -> PyResult<Value> {
    call(rt, proxy, Value::UNDEFINED, args)
}

/// A callable that calls the callable proxy `callable` with `receiver` as `this`, for a
/// method call (`obj.method()`) whose method is a proxy.
///
/// # Errors
/// Propagates allocation failures.
pub(super) fn bind_method(rt: &mut Rt, callable: Value, receiver: Value) -> PyResult<Value> {
    let state = tuple::from_slice(rt, &[callable, receiver])?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, state);
        descr::new_native_function(rt, &BOUND_CALL, state)
    })
}

/// The callable a [`bind_method`] function calls, when `value` is one.
pub(super) fn bound_target(value: Value) -> Option<Value> {
    if !descr::native_def(value).is_some_and(|def| core::ptr::eq(def, &BOUND_CALL)) {
        return None;
    }
    let descr::NativeEntry::Bound { bound, .. } = descr::native_entry(value)? else { return None };
    let state = Gc::<Tuple>::downcast(bound)?;
    tuple::as_slice(&state).first().copied()
}

fn bound_call(rt: &mut Rt, state: Value, args: &[Value]) -> PyResult<Value> {
    let state = Gc::<Tuple>::downcast(state).expect("bound proxy state");
    let [callable, receiver] = *tuple::as_slice(&state) else { unreachable!("bound proxy state") };
    call(rt, callable, receiver, args)
}

/// `[[Call]]`: a proxy runs its `apply` trap; anything else is called with `this`.
///
/// # Errors
/// Whatever the trap or callee throws.
pub(super) fn call(rt: &mut Rt, func: Value, this: Value, args: &[Value]) -> PyResult<Value> {
    if modules::is_exotic(func) {
        return Err(type_error(rt, "Module is not a function"));
    }
    if !is_proxy(rt, func) {
        return call_this(rt, func, this, args);
    }
    rooted(rt, 5, |rt, roots| {
        let (target, handler) = parts(rt, func, "apply")?;
        roots.set(0, target);
        roots.set(1, handler);
        roots.set(2, this);
        let Some(trap) = trap(rt, handler, "apply")? else {
            return call_this(rt, target, this, args);
        };
        roots.set(3, trap);
        let array = list::from_slice(rt, args)?;
        roots.set(4, array);
        call_this(rt, trap, handler, &[target, this, array])
    })
}

/// `IsConstructor`.
pub(super) fn is_constructor(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if let Some(data) = native::get::<ProxyData>(&value) {
        if !is_callable(rt, value) {
            return Ok(false);
        }
        let target = data.target.get();
        super::check_native_stack(rt)?;
        return is_constructor(rt, target);
    }
    if let Some(state) = super::protos::bound_parts(value) {
        super::check_native_stack(rt)?;
        return is_constructor(rt, tuple::item(state, 0));
    }
    if let Some(function) = Gc::<Function>::exact(value) {
        let code = function.code();
        return Ok(!code.has_flags(CodeFlags::JS) || code.has_flags(CodeFlags::JS_CONSTRUCTABLE));
    }
    Ok(is_callable(rt, value))
}

/// `[[Construct]](args, newTarget)`: a proxy runs its `construct` trap; anything else is
/// constructed as `new` does, with the prototype taken from `new_target`.
///
/// # Errors
/// `TypeError` for a non-constructor; whatever the trap or constructor throws.
pub(super) fn construct(rt: &mut Rt, ctor: Value, args: &[Value], new_target: Value) -> PyResult<Value> {
    if modules::is_exotic(ctor) {
        return Err(type_error(rt, "Module is not a constructor"));
    }
    if !is_proxy(rt, ctor) {
        return ordinary_construct(rt, ctor, args, new_target);
    }
    rooted(rt, 5, |rt, roots| {
        let (target, handler) = parts(rt, ctor, "construct")?;
        roots.set(0, target);
        roots.set(1, handler);
        roots.set(2, new_target);
        if !is_constructor(rt, target)? {
            return Err(type_error(rt, "proxy is not a constructor"));
        }
        let Some(trap) = trap(rt, handler, "construct")? else {
            return construct(rt, target, args, new_target);
        };
        roots.set(3, trap);
        let array = list::from_slice(rt, args)?;
        roots.set(4, array);
        let result = call_this(rt, trap, handler, &[target, array, new_target])?;
        if !is_js_object(result) {
            return Err(type_error(rt, "'construct' on proxy: trap returned non-object"));
        }
        Ok(result)
    })
}

fn ordinary_construct(rt: &mut Rt, ctor: Value, args: &[Value], new_target: Value) -> PyResult<Value> {
    if let Some(state) = super::protos::bound_parts(ctor) {
        // A bound function constructs its target with the bound arguments first; the bound
        // `this` is ignored, and `new.target` naming the bound function names the target.
        let saved = tuple::as_slice(&state);
        let target = saved[0];
        if !is_constructor(rt, target)? {
            return Err(type_error(rt, "Bound function target is not a constructor"));
        }
        let mut all = saved[2..].to_vec();
        all.extend_from_slice(args);
        let new_target = if new_target == ctor { target } else { new_target };
        return construct(rt, target, &all, new_target);
    }
    if new_target != ctor {
        if let Some(function) = Gc::<Function>::exact(ctor)
            && function.code().has_flags(CodeFlags::JS_CONSTRUCTABLE)
        {
            return rooted(rt, 2, |rt, roots| {
                let key = rt.name(objects::Name::Prototype);
                let proto = get(rt, new_target, key, new_target)?;
                let proto = if is_js_object(proto) { proto } else { state_rt(rt, &JS_OBJECT_PROTO_KEY) };
                roots.set(0, proto);
                let object = new_proto_dict_rt(rt, proto)?;
                roots.set(1, object);
                let result = super::new_target::constructing(rt, ctor, new_target, |rt| call_this(rt, ctor, object, args))?;
                Ok(super::js_new_result(object, result))
            });
        }
        if let (Some(class), Some(derived)) = (Gc::<Type>::downcast(ctor), Gc::<Type>::downcast(new_target))
            && mro::is_subtype(derived, class)
            && let Some(JsNewPlan::Class(_, init)) = super::js_class_new_plan(rt, class)
        {
            return rooted(rt, 2, |rt, roots| {
                let init = init.value(rt);
                roots.set(0, init);
                let object = typeops::allocate_instance(rt, derived, args, Value::NONE)?;
                roots.set(1, object);
                let result = objects::call::call_with_self(rt, init, object, args, Value::NONE)?;
                Ok(super::js_new_result(object, result))
            });
        }
    }
    if new_target != ctor {
        return super::new_target::construct_as(rt, ctor, args, new_target);
    }
    let mut all = Vec::with_capacity(args.len() + 1);
    all.push(ctor);
    all.extend_from_slice(args);
    super::js_new(rt, Value::NONE, &all)
}

// ---------------------------------------------------------------------------------------
// The object internal methods.
// ---------------------------------------------------------------------------------------

/// `[[GetPrototypeOf]]`.
///
/// # Errors
/// Whatever a trap throws; `TypeError` for a broken invariant or a revoked proxy.
pub(super) fn get_prototype_of(rt: &mut Rt, object: Value) -> PyResult<Value> {
    if modules::is_exotic(object) {
        return modules::get_prototype_of(rt, object);
    }
    if !is_proxy(rt, object) {
        return properties::object_prototype(rt, object);
    }
    rooted(rt, 3, |rt, roots| {
        let (target, handler) = parts(rt, object, "getPrototypeOf")?;
        roots.set(0, target);
        roots.set(1, handler);
        let Some(trap) = trap(rt, handler, "getPrototypeOf")? else {
            return get_prototype_of(rt, target);
        };
        let proto = call_this(rt, trap, handler, &[target])?;
        if !proto.is_none() && !is_js_object(proto) {
            return Err(type_error(rt, "'getPrototypeOf' on proxy: trap returned neither object nor null"));
        }
        roots.set(2, proto);
        if is_extensible(rt, target)? {
            return Ok(proto);
        }
        if get_prototype_of(rt, target)? != proto {
            return Err(type_error(
                rt,
                "'getPrototypeOf' on proxy: proxy target is non-extensible but the trap did not return its actual prototype",
            ));
        }
        Ok(proto)
    })
}

/// `[[SetPrototypeOf]]`: whether the prototype is `proto` afterwards.
///
/// # Errors
/// `TypeError` when `proto` is neither an object nor `null`; whatever a trap throws.
pub(super) fn set_prototype_of(rt: &mut Rt, object: Value, proto: Value) -> PyResult<bool> {
    if !proto.is_none() && !is_js_object(proto) {
        return Err(type_error(rt, "Object prototype may only be an Object or null"));
    }
    if modules::is_exotic(object) {
        return modules::set_prototype_of(rt, object, proto);
    }
    if !is_proxy(rt, object) {
        return Ok(properties::object_set_prototype(rt, object, proto)?.is_ok());
    }
    rooted(rt, 3, |rt, roots| {
        let (target, handler) = parts(rt, object, "setPrototypeOf")?;
        roots.set(0, target);
        roots.set(1, handler);
        roots.set(2, proto);
        let Some(trap) = trap(rt, handler, "setPrototypeOf")? else {
            return set_prototype_of(rt, target, proto);
        };
        if !js_truthy(call_this(rt, trap, handler, &[target, proto])?) {
            return Ok(false);
        }
        if is_extensible(rt, target)? {
            return Ok(true);
        }
        if get_prototype_of(rt, target)? != proto {
            return Err(type_error(
                rt,
                "'setPrototypeOf' on proxy: trap returned truish for setting a new prototype on the non-extensible proxy target",
            ));
        }
        Ok(true)
    })
}

/// `[[IsExtensible]]`.
///
/// # Errors
/// Whatever a trap throws; `TypeError` for a broken invariant.
pub(super) fn is_extensible(rt: &mut Rt, object: Value) -> PyResult<bool> {
    if modules::is_exotic(object) {
        return Ok(modules::is_extensible(object));
    }
    if !is_proxy(rt, object) {
        return Ok(properties::object_extensible(rt, object));
    }
    rooted(rt, 2, |rt, roots| {
        let (target, handler) = parts(rt, object, "isExtensible")?;
        roots.set(0, target);
        roots.set(1, handler);
        let Some(trap) = trap(rt, handler, "isExtensible")? else {
            return is_extensible(rt, target);
        };
        let result = js_truthy(call_this(rt, trap, handler, &[target])?);
        if result != is_extensible(rt, target)? {
            return Err(type_error(
                rt,
                format_args!("'isExtensible' on proxy: trap result does not reflect extensibility of proxy target (which is '{}')", !result),
            ));
        }
        Ok(result)
    })
}

/// `[[PreventExtensions]]`: whether the object is non-extensible afterwards.
///
/// # Errors
/// Whatever a trap throws; `TypeError` for a broken invariant.
pub(super) fn prevent_extensions(rt: &mut Rt, object: Value) -> PyResult<bool> {
    if modules::is_exotic(object) {
        return Ok(modules::prevent_extensions(object));
    }
    if !is_proxy(rt, object) {
        return properties::object_prevent_extensions(rt, object);
    }
    rooted(rt, 2, |rt, roots| {
        let (target, handler) = parts(rt, object, "preventExtensions")?;
        roots.set(0, target);
        roots.set(1, handler);
        let Some(trap) = trap(rt, handler, "preventExtensions")? else {
            return prevent_extensions(rt, target);
        };
        let result = js_truthy(call_this(rt, trap, handler, &[target])?);
        if result && is_extensible(rt, target)? {
            return Err(type_error(rt, "'preventExtensions' on proxy: trap returned truish but the proxy target is extensible"));
        }
        Ok(result)
    })
}

/// A proxy's `[[GetOwnProperty]]`; `properties::reflect_own` answers every other value.
///
/// # Errors
/// Whatever a trap throws; `TypeError` for a broken invariant or a revoked proxy.
pub(super) fn own_property(rt: &mut Rt, proxy: Value, key: Value) -> PyResult<Option<Property>> {
    if modules::is_exotic(proxy) {
        return modules::own_property(rt, proxy, key);
    }
    rooted(rt, 7, |rt, roots| {
        let (target, handler) = parts(rt, proxy, "getOwnPropertyDescriptor")?;
        roots.set(0, target);
        roots.set(1, handler);
        roots.set(2, key);
        let Some(trap) = trap(rt, handler, "getOwnPropertyDescriptor")? else {
            return properties::reflect_own(rt, target, key);
        };
        let result = call_this(rt, trap, handler, &[target, key])?;
        if !result.is_undefined() && !is_js_object(result) {
            return Err(type_error(rt, format_args!(
                "'getOwnPropertyDescriptor' on proxy: trap returned neither object nor undefined for property '{}'",
                shown(key),
            )));
        }
        roots.set(3, result);
        let current = properties::reflect_own(rt, target, key)?;
        if result.is_undefined() {
            let Some(current) = current else { return Ok(None) };
            if !current.configurable() {
                return Err(type_error(rt, format_args!(
                    "'getOwnPropertyDescriptor' on proxy: trap returned undefined for property '{}' which is non-configurable in the proxy target",
                    shown(key),
                )));
            }
            if !is_extensible(rt, target)? {
                return Err(type_error(rt, format_args!(
                    "'getOwnPropertyDescriptor' on proxy: trap returned undefined for property '{}' which exists in the non-extensible proxy target",
                    shown(key),
                )));
            }
            return Ok(None);
        }
        let extensible = is_extensible(rt, target)?;
        let reported = Descriptor::parse(rt, result, &mut roots.split_at_mut(4).1)?.completed();
        if !reported.compatible(current, extensible) {
            return Err(type_error(rt, format_args!(
                "'getOwnPropertyDescriptor' on proxy: trap returned descriptor for property '{}' that is incompatible with the existing property in the proxy target",
                shown(key),
            )));
        }
        let complete = reported.complete();
        if !complete.configurable() {
            if current.is_none_or(Property::configurable) {
                return Err(type_error(rt, format_args!(
                    "'getOwnPropertyDescriptor' on proxy: trap reported non-configurability for property '{}' which is either non-existent or configurable in the proxy target",
                    shown(key),
                )));
            }
            if reported.writable() == Some(false) && current.is_some_and(|current| !current.accessor() && current.writable()) {
                return Err(type_error(rt, format_args!(
                    "'getOwnPropertyDescriptor' on proxy: trap reported non-configurable and writable for property '{}' which is non-configurable, non-writable in the proxy target",
                    shown(key),
                )));
            }
        }
        Ok(Some(complete))
    })
}

/// `[[DefineOwnProperty]]` from a JS descriptor object: whether it was accepted.
///
/// # Errors
/// `TypeError` for a malformed descriptor or a broken invariant; whatever a trap throws.
pub(super) fn define_own_property(rt: &mut Rt, object: Value, key: Value, descriptor: Value) -> PyResult<bool> {
    rooted(rt, 4, |rt, roots| {
        roots.set(3, key);
        let requested = Descriptor::parse(rt, descriptor, roots)?;
        Ok(define(rt, object, key, &requested)?.is_ok())
    })
}

/// `CreateDataProperty`: defines `value` as `object`'s own writable, enumerable and
/// configurable data property `key`, or reports the refusal (a proxy's `defineProperty`
/// trap answers for it).
///
/// # Errors
/// Whatever a trap throws; `TypeError` for a broken proxy invariant.
pub(super) fn create_data_property(rt: &mut Rt, object: Value, key: Value, value: Value) -> PyResult<Outcome> {
    define(rt, object, key, &Descriptor::plain(value))
}

/// `[[DefineOwnProperty]]` of a parsed descriptor, whose values the caller keeps alive.
fn define(rt: &mut Rt, object: Value, key: Value, requested: &Descriptor) -> PyResult<Outcome> {
    if modules::is_exotic(object) {
        return modules::define(rt, object, key, requested);
    }
    if !is_proxy(rt, object) {
        return properties::define_own(rt, object, key, requested);
    }
    rooted(rt, 4, |rt, roots| {
        let (target, handler) = parts(rt, object, "defineProperty")?;
        roots.set(0, target);
        roots.set(1, handler);
        roots.set(2, key);
        let Some(trap) = trap(rt, handler, "defineProperty")? else {
            return define(rt, target, key, requested);
        };
        let descriptor = requested.to_object(rt)?;
        roots.set(3, descriptor);
        if !js_truthy(call_this(rt, trap, handler, &[target, key, descriptor])?) {
            return Ok(Err("'defineProperty' on proxy: trap returned falsish"));
        }
        let current = properties::reflect_own(rt, target, key)?;
        let extensible = is_extensible(rt, target)?;
        let setting_non_configurable = requested.configurable() == Some(false);
        let broken = match current {
            None => !extensible || setting_non_configurable,
            Some(current) => {
                !requested.compatible(Some(current), extensible)
                    || (setting_non_configurable && current.configurable())
                    || (!current.accessor()
                        && !current.configurable()
                        && current.writable()
                        && requested.writable() == Some(false))
            }
        };
        if broken {
            return Err(type_error(rt, format_args!(
                "'defineProperty' on proxy: trap returned truish for defining property '{}' which is incompatible with the proxy target",
                shown(key),
            )));
        }
        Ok(Ok(()))
    })
}

/// `[[HasProperty]]`.
///
/// # Errors
/// Whatever a trap or getter throws; `TypeError` for a broken invariant.
pub(super) fn has(rt: &mut Rt, object: Value, key: Value) -> PyResult<bool> {
    if modules::is_exotic(object) {
        return modules::has(rt, object, key);
    }
    if !is_proxy(rt, object) {
        return has_property(rt, object, key);
    }
    rooted(rt, 3, |rt, roots| {
        let (target, handler) = parts(rt, object, "has")?;
        roots.set(0, target);
        roots.set(1, handler);
        roots.set(2, key);
        let Some(trap) = trap(rt, handler, "has")? else {
            return has(rt, target, key);
        };
        if js_truthy(call_this(rt, trap, handler, &[target, key])?) {
            return Ok(true);
        }
        if let Some(current) = properties::reflect_own(rt, target, key)? {
            if !current.configurable() {
                return Err(type_error(rt, format_args!(
                    "'has' on proxy: trap returned falsish for property '{}' which exists in the proxy target as non-configurable",
                    shown(key),
                )));
            }
            if !is_extensible(rt, target)? {
                return Err(type_error(rt, format_args!(
                    "'has' on proxy: trap returned falsish for property '{}' but the proxy target is not extensible",
                    shown(key),
                )));
            }
        }
        Ok(false)
    })
}

/// `[[Get]](key, receiver)` for a property key.
///
/// # Errors
/// Whatever a trap or getter throws; `TypeError` for a broken invariant.
pub(crate) fn get(rt: &mut Rt, object: Value, key: Value, receiver: Value) -> PyResult<Value> {
    if modules::is_exotic(object) {
        return modules::get(rt, object, key);
    }
    if !is_proxy(rt, object) {
        if receiver == object {
            return get_prop(rt, object, key);
        }
        if Gc::<Dict>::downcast(object).is_some() {
            return Ok(super::ops_helpers::lookup_chain(rt, object, receiver, key, true)?.unwrap_or(Value::UNDEFINED));
        }
        // `OrdinaryGet` with another receiver: accessors run against it.
        return rooted(rt, 3, |rt, roots| {
            roots.set(0, object);
            roots.set(1, key);
            roots.set(2, receiver);
            if let Some(property) = properties::reflect_own(rt, object, key)? {
                return property.read(rt, receiver);
            }
            if super::typed_array::element_key(object, key) { return Ok(Value::UNDEFINED); }
            let parent = get_prototype_of(rt, object)?;
            if parent.is_none() || !is_js_object(parent) {
                return Ok(Value::UNDEFINED);
            }
            get(rt, parent, key, receiver)
        });
    }
    rooted(rt, 5, |rt, roots| {
        let (target, handler) = parts(rt, object, "get")?;
        roots.set(0, target);
        roots.set(1, handler);
        roots.set(2, key);
        roots.set(3, receiver);
        let Some(trap) = trap(rt, handler, "get")? else {
            return get(rt, target, key, receiver);
        };
        let result = call_this(rt, trap, handler, &[target, key, receiver])?;
        roots.set(4, result);
        if let Some(current) = properties::reflect_own(rt, target, key)?
            && !current.configurable()
        {
            if !current.accessor() && !current.writable() && !properties::same_value(result, current.value()) {
                return Err(type_error(rt, format_args!(
                    "'get' on proxy: property '{}' is a read-only and non-configurable data property on the proxy target but the proxy did not return its actual value",
                    shown(key),
                )));
            }
            if current.accessor() && current.getter().is_undefined() && !result.is_undefined() {
                return Err(type_error(rt, format_args!(
                    "'get' on proxy: property '{}' is a non-configurable accessor property on the proxy target and does not have a getter function, but the trap did not return 'undefined'",
                    shown(key),
                )));
            }
        }
        Ok(result)
    })
}

/// `[[Set]](key, value, receiver)` for a property key: whether the assignment happened.
///
/// # Errors
/// Whatever a trap or setter throws; `TypeError` for a broken invariant.
pub(crate) fn set(rt: &mut Rt, object: Value, key: Value, value: Value, receiver: Value) -> PyResult<bool> {
    if modules::is_exotic(object) {
        return modules::set_property(rt, object, key, value);
    }
    if !is_proxy(rt, object) {
        return ordinary_set(rt, object, key, value, receiver);
    }
    rooted(rt, 5, |rt, roots| {
        let (target, handler) = parts(rt, object, "set")?;
        roots.set(0, target);
        roots.set(1, handler);
        roots.set(2, key);
        roots.set(3, value);
        roots.set(4, receiver);
        let Some(trap) = trap(rt, handler, "set")? else {
            return set(rt, target, key, value, receiver);
        };
        if !js_truthy(call_this(rt, trap, handler, &[target, key, value, receiver])?) {
            return Ok(false);
        }
        if let Some(current) = properties::reflect_own(rt, target, key)?
            && !current.configurable()
        {
            if !current.accessor() && !current.writable() && !properties::same_value(value, current.value()) {
                return Err(type_error(rt, format_args!(
                    "'set' on proxy: trap returned truish for property '{}' which exists in the proxy target as a non-configurable and non-writable data property with a different value",
                    shown(key),
                )));
            }
            if current.accessor() && current.setter().is_undefined() {
                return Err(type_error(rt, format_args!(
                    "'set' on proxy: trap returned truish for property '{}' which exists in the proxy target as a non-configurable and non-writable accessor property without a setter",
                    shown(key),
                )));
            }
        }
        Ok(true)
    })
}

/// The ordinary `[[Set]]` of a value that is not a proxy.
fn ordinary_set(rt: &mut Rt, object: Value, key: Value, value: Value, receiver: Value) -> PyResult<bool> {
    if let Some(done) = super::typed_array::set_property_checked(rt, object, key, value, receiver)? {
        return Ok(done);
    }
    if receiver == object {
        if let Some(storage) = Gc::<Dict>::downcast(object) {
            return Ok(properties::assign(rt, storage, key, value)?.is_ok());
        }
        // An array reports a refused element or `length` store below instead of throwing.
        if super::js_array(rt, object).is_none()
            && !super::native_props::applies(rt, object)
            && !super::typed_array::is_buffer_family(object)
            && super::class_prototype::descriptor_storage(rt, object).is_none()
            && !super::class_prototype::follows_js_chain(rt, object) {
            super::ops_helpers::set_prop(rt, object, key, value)?;
            return Ok(true);
        }
    }
    // `OrdinarySet` through the internal methods: find the property along `object`'s
    // chain, then store into the receiver through its own internal methods.
    rooted(rt, 4, |rt, roots| {
        roots.set(0, object);
        roots.set(1, key);
        roots.set(2, value);
        roots.set(3, receiver);
        let found = properties::reflect_own(rt, object, key)?;
        let property = match found {
            Some(property) => property,
            None => {
                if let Some(done) = super::native_props::inherited_host_set(rt, object, key, value, receiver) {
                    return done;
                }
                let parent = get_prototype_of(rt, object)?;
                if is_js_object(parent) {
                    return set(rt, parent, key, value, receiver);
                }
                Property::data(Value::UNDEFINED, true, true, true)
            }
        };
        if property.accessor() {
            let setter = property.setter();
            if setter.is_undefined() {
                return Ok(false);
            }
            call_this(rt, setter, receiver, &[value])?;
            return Ok(true);
        }
        if !property.writable() || !is_js_object(receiver) {
            return Ok(false);
        }
        if let Some(existing) = properties::reflect_own(rt, receiver, key)? {
            if existing.accessor() || !existing.writable() {
                return Ok(false);
            }
            return Ok(define(rt, receiver, key, &Descriptor::value_only(value))?.is_ok());
        }
        Ok(define(rt, receiver, key, &Descriptor::plain(value))?.is_ok())
    })
}

/// `[[Delete]]` for a property key: whether the property is gone.
///
/// # Errors
/// Whatever a trap throws; `TypeError` for a broken invariant.
pub(super) fn delete(rt: &mut Rt, object: Value, key: Value) -> PyResult<bool> {
    if modules::is_exotic(object) {
        return modules::delete(rt, object, key);
    }
    if !is_proxy(rt, object) {
        if let Some(done) = super::typed_array::delete_property_checked(rt, object, key)? {
            return Ok(done);
        }
        if let Some(outcome) = super::native_props::remove(rt, object, key)? {
            return Ok(outcome.is_ok());
        }
        if let Some(storage) = Gc::<Dict>::downcast(object) {
            if super::lazy_globals::delete(rt, object, key).is_err() {
                return Ok(false);
            }
            return Ok(properties::remove(rt, storage, key)?.is_ok());
        }
        if let Some(outcome) = super::class_prototype::delete_property(rt, object, key)? {
            return Ok(outcome.is_ok());
        }
        if let Some(function) = super::function_props::js_function(object) {
            return Ok(super::function_props::delete(rt, function, key)?.is_ok());
        }
        return Ok(js_truthy(super::js_delete_prop(rt, Value::NONE, &[object, key])?));
    }
    rooted(rt, 3, |rt, roots| {
        let (target, handler) = parts(rt, object, "deleteProperty")?;
        roots.set(0, target);
        roots.set(1, handler);
        roots.set(2, key);
        let Some(trap) = trap(rt, handler, "deleteProperty")? else {
            return delete(rt, target, key);
        };
        if !js_truthy(call_this(rt, trap, handler, &[target, key])?) {
            return Ok(false);
        }
        if let Some(current) = properties::reflect_own(rt, target, key)? {
            if !current.configurable() {
                return Err(type_error(rt, format_args!(
                    "'deleteProperty' on proxy: trap returned truish for property '{}' which is non-configurable in the proxy target",
                    shown(key),
                )));
            }
            if !is_extensible(rt, target)? {
                return Err(type_error(rt, format_args!(
                    "'deleteProperty' on proxy: trap returned truish for property '{}' but the proxy target is non-extensible",
                    shown(key),
                )));
            }
        }
        Ok(true)
    })
}

/// `[[OwnPropertyKeys]]`: a fresh array of the own string keys (array indices ascending,
/// then insertion order) followed by the own symbol keys.
///
/// # Errors
/// Whatever a trap throws; `TypeError` for a malformed trap result or a broken invariant.
pub(super) fn own_keys(rt: &mut Rt, object: Value) -> PyResult<Gc<List>> {
    if let Some(result) = properties::small_key_list(rt, object)? {
        return Ok(result);
    }
    if modules::is_exotic(object) {
        return modules::own_keys(rt, object);
    }
    if !is_proxy(rt, object) {
        return ordinary_own_keys(rt, object);
    }
    rooted(rt, 3, |rt, roots| {
        let (target, handler) = parts(rt, object, "ownKeys")?;
        roots.set(0, target);
        roots.set(1, handler);
        let Some(trap) = trap(rt, handler, "ownKeys")? else {
            return own_keys(rt, target);
        };
        roots.set(2, trap);
        checked_own_keys(rt, target, handler, trap)
    })
}

fn ordinary_own_keys(rt: &mut Rt, object: Value) -> PyResult<Gc<List>> {
    if let Some(keys) = super::class_prototype::own_keys(rt, object)? {
        return Ok(keys);
    }
    rooted(rt, 2, |rt, roots| {
        if let Some(storage) = Gc::<Dict>::downcast(object) {
            let out = list::with_capacity(rt, dict::len(storage) + 1)?;
            roots.set(0, out.value(rt));
            // A builtin prototype's `@@iterator` lives in a state slot, first among its symbols.
            let mut iterator = super::control::builtin_iterator_own(rt, object).then(|| symbols::iterator(rt, false));
            super::object_literal::visit_dict_keys(rt, storage, true, |rt, _, key| {
                if symbols::is_symbol_value(key)
                    && let Some(first) = iterator.take()
                {
                    list::append(rt, out, first)?;
                }
                list::append(rt, out, key)
            })?;
            if let Some(first) = iterator {
                list::append(rt, out, first)?;
            }
            // The global object's pending host globals, among its string keys.
            let pending = list::with_capacity(rt, 0)?;
            roots.set(1, pending.value(rt));
            super::lazy_globals::append_names(rt, object, pending, false)?;
            let strings = (0..list::len(out))
                .take_while(|&index| !symbols::is_symbol_value(list::item_at(out, index).expect("own key")))
                .count();
            for index in 0..list::len(pending) {
                let name = list::item_at(pending, index).expect("pending global");
                list::insert(rt, out, (strings + index) as isize, name)?;
            }
            super::lazy_globals::order_reserved(rt, object, out, strings + list::len(pending))?;
            return Ok(out);
        }
        let out = super::string_keys(rt, object, false)?;
        roots.set(0, out.value(rt));
        match super::js_array(rt, object) {
            Some(items) => super::array_props::append_own_symbols(rt, items, out)?,
            None => symbols::append_own_symbols(rt, object, out)?,
        }
        Ok(out)
    })
}

/// The `ownKeys` trap's result checked against its invariants (ES2024 §10.5.11).
fn checked_own_keys(rt: &mut Rt, target: Value, handler: Value, trap: Value) -> PyResult<Gc<List>> {
    rooted(rt, 4, |rt, roots| {
        let result = call_this(rt, trap, handler, &[target])?;
        roots.set(0, result);
        let keys = list_from_array_like(rt, result, true)?;
        roots.set(1, keys.value(rt));
        let unchecked = dict::with_capacity(rt, list::len(keys))?;
        roots.set(2, unchecked.value(rt));
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).expect("trap result key");
            if dict::lookup(rt, unchecked, key)?.is_some() {
                return Err(type_error(rt, format_args!(
                    "'ownKeys' on proxy: trap returned duplicate entries ('{}')",
                    shown(key),
                )));
            }
            dict::setitem(rt, unchecked, key, Value::TRUE)?;
        }
        let extensible = is_extensible(rt, target)?;
        let target_keys = own_keys(rt, target)?;
        roots.set(3, target_keys.value(rt));
        // Both lists hold keys of `target_keys`, which stays rooted and unchanged.
        let mut fixed = Vec::new();
        let mut configurable = Vec::new();
        for index in 0..list::len(target_keys) {
            let key = list::item_at(target_keys, index).expect("target key");
            match properties::reflect_own(rt, target, key)? {
                Some(property) if !property.configurable() => fixed.push(key),
                _ => configurable.push(key),
            }
        }
        if extensible && fixed.is_empty() {
            return Ok(keys);
        }
        for key in fixed {
            if dict::lookup(rt, unchecked, key)?.is_none() {
                return Err(type_error(rt, format_args!(
                    "'ownKeys' on proxy: trap result did not include '{}'",
                    shown(key),
                )));
            }
            dict::delitem(rt, unchecked, key)?;
        }
        if extensible {
            return Ok(keys);
        }
        for key in configurable {
            if dict::lookup(rt, unchecked, key)?.is_none() {
                return Err(type_error(rt, format_args!(
                    "'ownKeys' on proxy: trap result did not include '{}'",
                    shown(key),
                )));
            }
            dict::delitem(rt, unchecked, key)?;
        }
        if dict::len(unchecked) != 0 {
            return Err(type_error(rt, "'ownKeys' on proxy: trap returned extra keys but proxy target is non-extensible"));
        }
        Ok(keys)
    })
}

/// `CreateListFromArrayLike` into a fresh array; `keys` admits only strings and symbols.
fn list_from_array_like(rt: &mut Rt, source: Value, keys: bool) -> PyResult<Gc<List>> {
    if !is_js_object(source) {
        return Err(type_error(rt, "CreateListFromArrayLike called on non-object"));
    }
    let length = array_like_length(rt, source)?;
    collect_array_like(rt, source, length, keys)
}

fn array_like_length(rt: &mut Rt, source: Value) -> PyResult<usize> {
    if let Some(items) = Gc::<List>::exact(source) {
        return Ok(list::len(items));
    }
    let key = name(rt, "length")?;
    let length = get(rt, source, key, source)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, length);
        let length = js_to_number(rt, length)?;
        Ok(if length.is_nan() || length <= 0.0 { 0 } else { length.min(9.0e15) as usize })
    })
}

fn collect_array_like(rt: &mut Rt, source: Value, length: usize, keys: bool) -> PyResult<Gc<List>> {
    rooted(rt, 2, |rt, roots| {
        let out = list::with_capacity(rt, length.min(1 << 16))?;
        roots.set(0, out.value(rt));
        for index in 0..length {
            let item = if let Some(items) = Gc::<List>::exact(source) {
                super::ops_helpers::lookup_array_index(rt, items, index)?.unwrap_or(Value::UNDEFINED)
            } else {
                super::ops_helpers::get_elem(rt, source, int_value(index as i64))?
            };
            if keys && !item.is_str() && !symbols::is_symbol_value(item) {
                return Err(type_error(rt, "proxy [[OwnPropertyKeys]] must return an array with only string and symbol elements"));
            }
            roots.set(1, item);
            list::append(rt, out, item)?;
        }
        Ok(out)
    })
}

// ---------------------------------------------------------------------------------------
// Operations the runtime builds on the internal methods for proxies.
// ---------------------------------------------------------------------------------------

/// The own string keys of the proxy `proxy` (`Object.keys` with `enumerable_only`,
/// `Object.getOwnPropertyNames` without).
///
/// # Errors
/// Whatever a trap throws.
pub(super) fn string_keys(rt: &mut Rt, proxy: Value, enumerable_only: bool) -> PyResult<Gc<List>> {
    rooted(rt, 2, |rt, roots| {
        let keys = own_keys(rt, proxy)?;
        roots.set(0, keys.value(rt));
        let out = list::with_capacity(rt, list::len(keys))?;
        roots.set(1, out.value(rt));
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).expect("own key");
            if !key.is_str() {
                continue;
            }
            if enumerable_only && !properties::reflect_own(rt, proxy, key)?.is_some_and(Property::enumerable) {
                continue;
            }
            list::append(rt, out, key)?;
        }
        Ok(out)
    })
}

/// `Object.getOwnPropertySymbols` of the proxy `proxy`.
///
/// # Errors
/// Whatever a trap throws.
pub(super) fn symbol_keys(rt: &mut Rt, proxy: Value) -> PyResult<Value> {
    rooted(rt, 2, |rt, roots| {
        let keys = own_keys(rt, proxy)?;
        roots.set(0, keys.value(rt));
        let out = list::with_capacity(rt, 0)?;
        roots.set(1, out.value(rt));
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).expect("own key");
            if symbols::is_symbol_value(key) {
                list::append(rt, out, key)?;
            }
        }
        Ok(out.value(rt))
    })
}

/// `CopyDataProperties` from the proxy `source`: each own enumerable key with the value its
/// `get` trap reports, as a data property.
///
/// # Errors
/// Whatever a trap or `store` throws.
pub(super) fn copy_enumerable(
    rt: &mut Rt,
    source: Value,
    mut store: impl FnMut(&mut Rt, Value, Property) -> PyResult<()>,
) -> PyResult<()> {
    rooted(rt, 2, |rt, roots| {
        let keys = own_keys(rt, source)?;
        roots.set(0, keys.value(rt));
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).expect("own key");
            if properties::reflect_own(rt, source, key)?.is_some_and(Property::enumerable) {
                let value = get(rt, source, key, source)?;
                roots.set(1, value);
                store(rt, key, Property::data(value, true, true, true))?;
            }
        }
        Ok(())
    })
}

/// `SetIntegrityLevel` (`Object.freeze` with `frozen`, `Object.seal` without) on a proxy:
/// whether the proxy refused to become non-extensible.
///
/// # Errors
/// Whatever a trap throws; `TypeError` when a key cannot be locked.
pub(super) fn set_integrity_level(rt: &mut Rt, object: Value, frozen: bool) -> PyResult<bool> {
    if !prevent_extensions(rt, object)? {
        return Ok(false);
    }
    rooted(rt, 1, |rt, roots| {
        let keys = own_keys(rt, object)?;
        roots.set(0, keys.value(rt));
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).expect("own key");
            let writable = if frozen {
                match properties::reflect_own(rt, object, key)? {
                    None => continue,
                    Some(property) if property.accessor() => None,
                    Some(_) => Some(false),
                }
            } else {
                None
            };
            let outcome = define(rt, object, key, &Descriptor::locked(writable))?;
            properties::strict(rt, outcome)?;
        }
        Ok(true)
    })
}

/// `TestIntegrityLevel` (`Object.isFrozen` with `frozen`, `Object.isSealed` without).
///
/// # Errors
/// Whatever a trap throws.
pub(super) fn test_integrity_level(rt: &mut Rt, object: Value, frozen: bool) -> PyResult<bool> {
    if is_extensible(rt, object)? {
        return Ok(false);
    }
    rooted(rt, 1, |rt, roots| {
        let keys = own_keys(rt, object)?;
        roots.set(0, keys.value(rt));
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).expect("own key");
            if let Some(property) = properties::reflect_own(rt, object, key)?
                && (property.configurable() || (frozen && !property.accessor() && property.writable()))
            {
                return Ok(false);
            }
        }
        Ok(true)
    })
}

/// `IsArray`: a proxy answers for its target.
///
/// # Errors
/// `TypeError` for a revoked proxy; `RangeError` if recursion exhausts the stack.
pub(super) fn is_array(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if modules::is_exotic(value) {
        return Ok(false);
    }
    if !is_proxy(rt, value) {
        return Ok(super::arguments::is_array(rt, value));
    }
    let (target, _) = parts(rt, value, "IsArray")?;
    is_array(rt, target)
}

// ---------------------------------------------------------------------------------------
// Reflect.
// ---------------------------------------------------------------------------------------

/// The object a `Reflect` function operates on.
fn reflect_target(rt: &mut Rt, args: &[Value], function: &str) -> PyResult<Value> {
    let target = arg(args, 0);
    if !is_js_object(target) {
        return Err(type_error(rt, format_args!("Reflect.{function} called on non-object")));
    }
    Ok(target)
}

/// Snapshot the arguments before re-entering JS. Packed arrays need no property calls
/// or intermediate heap list; sparse/array-like inputs still observe every indexed Get.
pub(super) fn with_arguments(
    rt: &mut Rt,
    source: Value,
    invoke: impl FnOnce(&mut Rt, &[Value]) -> PyResult<Value>,
) -> PyResult<Value> {
    if let Some(items) = Gc::<List>::exact(source) {
        super::apply::check_count(rt, list::len(items))?;
        return super::protos::with_list_arguments(rt, items, invoke);
    }
    if !is_js_object(source) {
        return Err(type_error(rt, "CreateListFromArrayLike called on non-object"));
    }
    let len = array_like_length(rt, source)?;
    super::apply::check_count(rt, len)?;
    if len <= 8 {
        return rooted(rt, len, |rt, args| {
            for index in 0..len {
                let value = super::ops_helpers::get_elem(rt, source, int_value(index as i64))?;
                args.set(index, value);
            }
            invoke(rt, args)
        });
    }
    let items = collect_array_like(rt, source, len, false)?;
    super::protos::with_list_arguments(rt, items, invoke)
}

fn reflect_apply(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let func = arg(args, 0);
    if !is_callable(rt, func) {
        return Err(type_error(rt, "Reflect.apply requires the first argument be a function"));
    }
    let source = arg(args, 2);
    if !is_js_object(source) {
        return Err(type_error(rt, "Reflect.apply requires the third argument be an object"));
    }
    with_arguments(rt, source, |rt, values| super::apply::invoke(rt, func, arg(args, 1), values))
}

fn reflect_construct(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let ctor = arg(args, 0);
    let new_target = if args.len() > 2 { args[2] } else { ctor };
    if !is_constructor(rt, ctor)? || !is_constructor(rt, new_target)? {
        return Err(type_error(rt, "Reflect.construct called on non-constructor"));
    }
    with_arguments(rt, arg(args, 1), |rt, values| construct(rt, ctor, values, new_target))
}

/// The target and its property key (`ToPropertyKey` of argument 1), rooted for `body`.
fn with_key<R>(
    rt: &mut Rt,
    args: &[Value],
    function: &str,
    body: impl FnOnce(&mut Rt, Value, Value) -> PyResult<R>,
) -> PyResult<R> {
    let target = reflect_target(rt, args, function)?;
    let key = properties::key(rt, arg(args, 1))?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        body(rt, target, key)
    })
}

fn reflect_define_property(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    with_key(rt, args, "defineProperty", |rt, target, key| {
        define_own_property(rt, target, key, arg(args, 2)).map(Value::from_bool)
    })
}

fn reflect_delete_property(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    with_key(rt, args, "deleteProperty", |rt, target, key| delete(rt, target, key).map(Value::from_bool))
}

fn reflect_get(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    with_key(rt, args, "get", |rt, target, key| {
        let receiver = if args.len() > 2 { args[2] } else { target };
        get(rt, target, key, receiver)
    })
}

fn reflect_get_own_property_descriptor(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    with_key(rt, args, "getOwnPropertyDescriptor", |rt, target, key| {
        super::lazy_globals::reflect_own(rt, target, key)?.map_or(Ok(Value::UNDEFINED), |property| property.reflect(rt))
    })
}

fn reflect_get_prototype_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = reflect_target(rt, args, "getPrototypeOf")?;
    get_prototype_of(rt, target)
}

fn reflect_has(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    with_key(rt, args, "has", |rt, target, key| has(rt, target, key).map(Value::from_bool))
}

fn reflect_is_extensible(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = reflect_target(rt, args, "isExtensible")?;
    is_extensible(rt, target).map(Value::from_bool)
}

pub(super) fn reflect_own_keys(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = reflect_target(rt, args, "ownKeys")?;
    Ok(own_keys(rt, target)?.value(rt))
}

fn reflect_prevent_extensions(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = reflect_target(rt, args, "preventExtensions")?;
    prevent_extensions(rt, target).map(Value::from_bool)
}

fn reflect_set(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    with_key(rt, args, "set", |rt, target, key| {
        let receiver = if args.len() > 3 { args[3] } else { target };
        set(rt, target, key, arg(args, 2), receiver).map(Value::from_bool)
    })
}

fn reflect_set_prototype_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = reflect_target(rt, args, "setPrototypeOf")?;
    set_prototype_of(rt, target, arg(args, 1)).map(Value::from_bool)
}
