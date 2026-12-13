//! The JavaScript iteration protocol on top of the VM's Python iterators.
//!
//! [`get_iter`] acquires a synchronous iterator for `yield*`, async-from-sync and `GET_ITER`.
//! The scoped `for…of`, spread and destructuring paths in `control` use the same public
//! lookups, with specialized records for native steps:
//!
//! - Python tuples and Python generators are iterated by [`container::iter`];
//! - JS iterables call their `[Symbol.iterator]()`. A Python iterator it
//!   returns is used as is; any other object is wrapped in a [`JS_ITERATOR_RECORD_TYPE`]
//!   instance, the spec's iterator record: the `next` method is read once, each step calls it
//!   on the iterator and checks the `{ value, done }` result (an object, `done` read before
//!   `value`);
//! - a value without `Symbol.iterator` is iterated the Python way only when its type defines
//!   `__iter__` and the value is a Python interop object; a plain JS object (a dict) is
//!   not iterable, never an iterable of its keys.
//!
//! `JsCloseIterator(iterator, pending, async)` is `IteratorClose`/`AsyncIteratorClose` for
//! those iterators: a record calls its iterator's `return()` (looked up when closing), a sync
//! generator is closed natively, a Python async generator gets `aclose()`, the `for await`
//! adapter over a sync iterator closes that iterator, and native Python slot iterators
//! have nothing to close. `pending` is the exception the loop
//! exits with (`undefined` for a normal, `break` or `return` exit; a generator's
//! `GeneratorExit` and an async generator's `JsReturnSignal` count as returns). Under a
//! pending throw, close errors are dropped (the caller re-raises `pending`) unless they are
//! uncatchable host failures, which replace it; otherwise they propagate, and a `return()`
//! result that is not an object is a `TypeError`. The async form gives a promise for the
//! compiled `await` whenever there is a close to await, registered through the original
//! `Promise.prototype.then`.

mod native_proto;
pub use native_proto::{collection_next_def, collection_next_slot};
pub(super) use native_proto::{NativeKind, native_kind, next_name};

/// Whether this value uses one of the mutable intrinsic iterator prototypes,
/// not the attributes of its immutable Python storage type.
pub fn has_native_iterator_prototype(rt: &Rt, value: Value) -> bool {
    native_kind(rt, value).is_some()
}

use abi::Value;
use objects::dict::{self, Dict};
use objects::typeobj::IterNextFn;
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, TypeFlags, attribute,
    call, container, descr, instance, typeops,
};

use super::asyncfn::JS_ASYNC_GENERATOR_TYPE;
use super::ops_helpers::{get_prop, js_truthy, to_text};
use super::resource::{NATIVE_THEN_KEY, is_return_signal};
use super::{
    arg, asyncfn, call_this, is_callable, is_js_instance, is_js_object, name, promise, registered,
    symbols, type_error, vm_of,
};
use crate::generator::{self, AnyGen, GenKind, GenState};
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;
use compiler::Intrinsic;

/// The iterator record over an object returned by a JS `[Symbol.iterator]()`.
pub(super) static JS_ITERATOR_RECORD_TYPE: TypeKey = TypeKey::new("js.IteratorRecord");
static JS_ITERATOR_TYPE: TypeKey = TypeKey::new("js.Iterator");
static ITERATOR_PROTO: StateKey = StateKey::new("js.Iterator.prototype");
pub static ASYNC_GENERATOR_PROTO: StateKey = StateKey::new("js.AsyncGenerator.prototype");

/// Record field: the iterator object.
const ITERATOR: u32 = 0;
/// The `next` method, read once when the record was made.
const NEXT: u32 = 1;
/// `true` once the iteration is over: exhausted, failed or closed.
const DONE: u32 = 2;
/// Number of record fields.
const RECORD_FIELDS: u16 = 3;

/// Creates the iterator record type and installs the `JsCloseIterator` intrinsic. Runs after
/// `resource::install` (the cached `then`) and `asyncfn::install`.
///
/// # Errors
/// Propagates type-creation and allocation failures.
pub(crate) fn install(vm: &mut VmThread, globals: Gc<Dict>) -> PyResult<()> {
    install_prototypes(vm, globals)?;
    native_proto::install(vm)?;
    let base = vm.rt.ty(BuiltinType::Object);
    let mut layout = base.layout();
    layout.fields += RECORD_FIELDS;
    let ty = super::native_expando::new_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "IteratorRecord",
            module: "js",
            doc: None,
            layout,
            flags: TypeFlags::NONE,
            methods: RECORD_METHODS,
        },
        &[base],
    )?;
    ty.iternext.set(Some(record_step as IterNextFn));
    vm.register_type(&JS_ITERATOR_RECORD_TYPE, ty);
    let close = descr::new_native_function(&mut vm.rt, &JS_CLOSE_ITERATOR, Value::NONE)?;
    vm.set_intrinsic(Intrinsic::JsCloseIterator, close);
    Ok(())
}

// ---------------------------------------------------------------------------------------
fn install_prototypes(vm: &mut VmThread, globals: Gc<Dict>) -> PyResult<()> {
    let sync = install_proto(&mut vm.rt, false, &DISPOSE, &ITERATOR_SELF)?;
    vm.set_state(&ITERATOR_PROTO, sync);
    let asynchronous = install_proto(&mut vm.rt, true, &ASYNC_DISPOSE, &ASYNC_ITERATOR_SELF)?;
    let async_generator = super::properties::create(&mut vm.rt, asynchronous)?;
    vm.set_state(&ASYNC_GENERATOR_PROTO, async_generator);
    let storage = Gc::<Dict>::downcast(async_generator).expect("new async generator prototype");
    for def in asyncfn::GENERATOR_PROTO_METHODS {
        let key = name(&mut vm.rt, def.name)?;
        let method = descr::new_native_function(&mut vm.rt, def, Value::NONE)?;
        super::properties::install_data(&mut vm.rt, storage, key, method, BUILTIN)?;
    }
    let sync_generator = vm.state(&super::JS_GENERATOR_PROTO_KEY);
    super::properties::set_prototype(
        &mut vm.rt,
        Gc::<Dict>::exact(sync_generator).expect("sync generator prototype"),
        sync,
    )?;
    let tag_key = symbols::to_string_tag(&vm.rt);
    for (proto, tag) in [(sync_generator, "Generator"), (async_generator, "AsyncGenerator")] {
        let storage = Gc::<Dict>::downcast(proto).expect("generator prototype");
        let tag = super::new_str(&mut vm.rt, tag)?;
        super::properties::install_data(&mut vm.rt, storage, tag_key, tag, TAG)?;
    }
    install_iterator_tag(&mut vm.rt, sync, tag_key)?;
    let base = vm.rt.ty(BuiltinType::Object);
    let ctor = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "Iterator",
            module: "js",
            doc: None,
            layout: base.layout(),
            flags: TypeFlags::BASE_TYPE,
            methods: ITERATOR_METHODS,
        },
        &[base],
    )?;
    vm.register_type(&JS_ITERATOR_TYPE, ctor);
    let class = ctor.value(&vm.rt);
    super::put(&mut vm.rt, super::type_namespace(ctor), "prototype", sync)?;
    let constructor = name(&mut vm.rt, "constructor")?;
    let storage = Gc::<Dict>::exact(sync).expect("new prototype");
    super::properties::install_data(&mut vm.rt, storage, constructor, class, BUILTIN)?;
    super::put(&mut vm.rt, globals, "Iterator", class)
}

/// `Iterator.prototype[Symbol.toStringTag]`: an accessor whose getter answers `"Iterator"`
/// and whose setter defines the property on a receiver other than `Iterator.prototype`
/// (ES2025 `SetterThatIgnoresPrototypeProperties`), configurable only.
fn install_iterator_tag(rt: &mut Rt, prototype: Value, key: Value) -> PyResult<()> {
    if key.is_unbound() {
        return Ok(());
    }
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, prototype);
        let getter = descr::new_native_function(rt, &ITERATOR_TAG_GET, Value::NONE)?;
        roots.set(1, getter);
        let setter = descr::new_native_function(rt, &ITERATOR_TAG_SET, Value::NONE)?;
        roots.set(2, setter);
        let storage = Gc::<Dict>::exact(roots[0]).expect("Iterator.prototype is a dict");
        let attributes = super::properties::Attributes { writable: false, enumerable: false, configurable: true };
        // An intrinsic accessor: it leaves the prototype's keys version cacheable, which the
        // iteration proofs over `%IteratorPrototype%` (its `@@iterator`) guard.
        super::properties::install_intrinsic_accessor(rt, storage, key, roots[1], roots[2], attributes)
    })
}

static ITERATOR_TAG_GET: MethodDef =
    MethodDef::method("get [Symbol.toStringTag]", NativeFn::Positional { min: 1, max: 1, f: iterator_tag_get })
        .with_js_receiver();
static ITERATOR_TAG_SET: MethodDef =
    MethodDef::method("set [Symbol.toStringTag]", NativeFn::Positional { min: 2, max: 2, f: iterator_tag_set })
        .with_js_receiver();

fn iterator_tag_get(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    super::new_str(rt, "Iterator")
}

fn iterator_tag_set(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (this, value) = (args[0], args[1]);
    if !is_js_object(this) || this.is_none() {
        return Err(type_error(rt, "Iterator.prototype[Symbol.toStringTag] setter called on non-object"));
    }
    if this == super::state_rt(rt, &ITERATOR_PROTO) {
        return Err(type_error(rt, "Cannot assign to read only property 'Symbol(Symbol.toStringTag)' of object"));
    }
    let key = symbols::to_string_tag(rt);
    let done = if super::properties::reflect_own(rt, this, key)?.is_none() {
        super::properties::define_own(rt, this, key, &super::properties::Descriptor::plain(value))?.is_ok()
    } else {
        super::proxy::set(rt, this, key, value, this)?
    };
    if !done {
        return Err(type_error(rt, "Cannot assign to read only property 'Symbol(Symbol.toStringTag)' of object"));
    }
    Ok(Value::UNDEFINED)
}

/// Builtin prototype members: writable and configurable, but not enumerable.
const BUILTIN: super::properties::Attributes =
    super::properties::Attributes { writable: true, enumerable: false, configurable: true };

/// A prototype's `Symbol.toStringTag`: configurable only.
const TAG: super::properties::Attributes =
    super::properties::Attributes { writable: false, enumerable: false, configurable: true };

fn install_proto(
    rt: &mut Rt,
    asynchronous: bool,
    dispose: &'static MethodDef,
    identity: &'static MethodDef,
) -> PyResult<Value> {
    let prototype = dict::new(rt)?;
    let storage = Gc::<Dict>::exact(prototype).expect("fresh dict");
    for (key, def) in [
        (symbols::dispose(rt, asynchronous), dispose),
        (symbols::iterator(rt, asynchronous), identity),
    ] {
        let method = descr::new_native_function(rt, def, Value::NONE)?;
        super::properties::install_data(rt, storage, key, method, BUILTIN)?;
    }
    Ok(prototype)
}

static ITERATOR_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Keywords(iterator_new))];

fn iterator_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ctor = Gc::<objects::typeobj::Type>::downcast(class)
        .ok_or_else(|| type_error(rt, "Iterator constructor requires a class"))?;
    if Some(ctor) == super::type_rt(rt, &JS_ITERATOR_TYPE) {
        return Err(type_error(rt, "Iterator is an abstract class"));
    }
    instance::new(rt, ctor)
}

const fn proto_method(
    name: &'static str,
    f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> MethodDef {
    MethodDef::method(
        name,
        NativeFn::Positional {
            min: 1,
            max: NativeFn::VARARGS,
            f,
        },
    )
}

static DISPOSE: MethodDef =
    proto_method("[Symbol.dispose]", dispose_iterator).with_js_receiver();
static ASYNC_DISPOSE: MethodDef =
    proto_method("[Symbol.asyncDispose]", dispose_async_iterator).with_js_receiver();
static ITERATOR_SELF: MethodDef =
    proto_method("[Symbol.iterator]", iterator_self).with_js_receiver();
static ASYNC_ITERATOR_SELF: MethodDef =
    proto_method("[Symbol.asyncIterator]", iterator_self).with_js_receiver();

fn iterator_self(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(args[0])
}

/// Whether `value` is the unmodified `%IteratorPrototype%[Symbol.iterator]` native.
#[inline]
pub(super) fn is_iterator_self(value: Value) -> bool {
    descr::native_def(value).is_some_and(|def| core::ptr::eq(def, &ITERATOR_SELF))
}

fn dispose_iterator(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    call_return(rt, args[0])?;
    Ok(Value::UNDEFINED)
}

fn dispose_async_iterator(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    match call_return(&mut vm.rt, args[0]) {
        Ok(Some(result)) => {
            let awaited = asyncfn::to_promise(vm, result)?;
            then(vm, awaited, &CLOSE_SETTLED, None)
        }
        Ok(None) => {
            let target = promise::new_promise(vm)?;
            promise::fulfill(vm, target, Value::UNDEFINED)?;
            Ok(target)
        }
        Err(_) => {
            let reason = promise::caught(vm)?;
            let target = promise::new_promise(vm)?;
            promise::reject(vm, target, reason)?;
            Ok(target)
        }
    }
}

/// Keeps the legacy symbol aliases on the native storage type for Python interop.
/// The ECMAScript iterator instance's own and inherited properties are resolved
/// separately through the mutable intrinsic prototype (`native_proto`).
///
/// # Errors
/// Propagates allocation failures.
pub(super) fn install_iterator_symbols(rt: &mut Rt, ty: Gc<objects::typeobj::Type>, tag: &str) -> PyResult<()> {
    let namespace = super::type_namespace(ty);
    let iter_name = name(rt, "__iter__")?;
    if let Some(method) = dict::lookup(rt, namespace, iter_name)? {
        let key = symbols::iterator(rt, false);
        dict::setitem(rt, namespace, key, method)?;
    }
    let key = symbols::to_string_tag(rt);
    let tag = super::new_str(rt, tag)?;
    dict::setitem(rt, namespace, key, tag)
}

/// Shared generator prototype for native sync and async generator values.
pub(super) fn generator_proto(rt: &Rt, asynchronous: bool) -> Value {
    super::state_rt(
        rt,
        if asynchronous {
            &ASYNC_GENERATOR_PROTO
        } else {
            &super::JS_GENERATOR_PROTO_KEY
        },
    )
}

/// The function that made the JS generator object `value` (a raw generator, or the object
/// wrapping a JS async generator), and whether it is an async generator.
fn js_generator(rt: &Rt, value: Value) -> Option<(Gc<crate::function::Function>, bool)> {
    let (generator, asynchronous) = match AnyGen::downcast(value) {
        Some(generator) if generator.kind() == GenKind::Generator => (generator, false),
        Some(_) => return None,
        None => (super::asyncfn::raw_async_generator(rt, value)?, true),
    };
    let function = generator.func();
    function.code().has_flags(compiler::CodeFlags::JS).then_some((function, asynchronous))
}

/// `value` when it is an object (not `null`).
fn object_or(value: Value, fallback: Value) -> Value {
    if is_js_object(value) && !value.is_none() { value } else { fallback }
}

/// Where a lookup on the JS generator object `value` without an own property table continues
/// (`OrdinaryCreateFromConstructor` gave it its function's `prototype`): that object, or
/// `%GeneratorPrototype%` (`%AsyncGeneratorPrototype%`) while the function's `prototype`
/// was never made, which then has no properties of its own. `None` for anything else.
/// Never allocates.
pub(super) fn generator_lookup_start(rt: &Rt, value: Value) -> Option<Value> {
    let (function, asynchronous) = js_generator(rt, value)?;
    let fallback = generator_proto(rt, asynchronous);
    Some(super::function_props::generator_lookup_start(rt, function).map_or(fallback, |start| object_or(start, fallback)))
}

/// Where `[[Get]]`, `HasProperty` and method loads on `value` go on past its own properties,
/// ahead of its Python attributes: for a raw generator object its function's `prototype`
/// ([`generator_lookup_start`]) or `Generator.prototype`; for a JS async generator object its
/// function's `prototype` or `AsyncGenerator.prototype`. `None` for anything else.
pub(super) fn generator_member_start(rt: &Rt, value: Value) -> Option<Value> {
    if AnyGen::downcast(value).is_some() {
        return Some(generator_lookup_start(rt, value).unwrap_or_else(|| generator_proto(rt, false)));
    }
    super::asyncfn::is_async_generator(rt, value)
        .then(|| generator_lookup_start(rt, value).unwrap_or_else(|| generator_proto(rt, true)))
}

/// The `[[Prototype]]` of the JS generator object `value` without an own override, making its
/// function's `prototype` if nobody did yet; `None` for anything else.
pub(super) fn generator_prototype(rt: &mut Rt, value: Value) -> PyResult<Option<Value>> {
    let Some((function, asynchronous)) = js_generator(rt, value) else { return Ok(None) };
    let fallback = generator_proto(rt, asynchronous);
    let proto = super::function_props::generator_prototype(rt, function)?;
    Ok(Some(object_or(proto, fallback)))
}

/// Gives the new JS generator object `object` its own `[[Prototype]]` when its function's
/// `prototype` changed since the function's first generator objects were made.
pub(crate) fn adopt_generator_prototype(rt: &mut Rt, object: AnyGen) -> PyResult<()> {
    let Some((function, false)) = js_generator(rt, object.value()) else { return Ok(()) };
    let fallback = generator_proto(rt, false);
    super::function_props::adopt_generator_prototype(rt, function, object.value(), fallback)
}

/// [`adopt_generator_prototype`] for the object `wrapper` of the JS async generator `raw`.
pub(super) fn adopt_async_generator_prototype(rt: &mut Rt, raw: AnyGen, wrapper: Value) -> PyResult<()> {
    let function = raw.func();
    if !function.code().has_flags(compiler::CodeFlags::JS) {
        return Ok(());
    }
    let fallback = generator_proto(rt, true);
    super::function_props::adopt_generator_prototype(rt, function, wrapper, fallback)
}

/// Whether a method lookup on the generator object `value` (with no own property table)
/// starts at `%GeneratorPrototype%` itself: a Python generator, or a JS generator whose
/// function's `prototype` was never made or is still the untouched object made for it (no
/// own properties, `%GeneratorPrototype%` its `[[Prototype]]`). A JS async generator object
/// without own property table answers the same of its function (for
/// `%AsyncGeneratorPrototype%`), a raw async generator `false`. What the method caches of
/// `gen.next()` guard per hit; never allocates.
#[inline]
pub fn generator_default_start(rt: &Rt, value: Value) -> bool {
    match AnyGen::downcast(value) {
        Some(generator) if generator.kind() == GenKind::Generator => {
            if !super::function_props::generator_tables(false) {
                return true;
            }
            let function = generator.func();
            !function.code().has_flags(compiler::CodeFlags::JS) || function_default_start(rt, function, false)
        }
        Some(_) => false,
        // A JS async generator object: no own property table (so no `[[Prototype]]`
        // override) either.
        None => super::asyncfn::plain_raw_generator(rt, value)
            .is_some_and(|raw| function_default_start(rt, raw.func(), true)),
    }
}

/// [`generator_default_start`] of `value`, an object of the JS async generator type (which
/// a caller's type guard proved): what a cached method of that type checks per hit.
#[inline]
pub fn async_generator_default_start(rt: &Rt, value: Value) -> bool {
    super::asyncfn::plain_raw_generator_of(value).is_some_and(|raw| function_default_start(rt, raw.func(), true))
}

/// Whether the objects of the JS generator function `function` (async ones when
/// `asynchronous`) start their lookups at `%GeneratorPrototype%` (or its async sibling):
/// its `prototype` was never made, or is still the untouched object made for it.
#[inline(always)]
fn function_default_start(rt: &Rt, function: Gc<crate::function::Function>, asynchronous: bool) -> bool {
    // Almost every generator function never had its `prototype` (or any own property) made.
    if !super::function_props::generator_tables(asynchronous) || !super::function_props::has_own_table(function) {
        return true;
    }
    let Some(start) = super::function_props::generator_lookup_start(rt, function) else { return true };
    let instances = generator_proto(rt, asynchronous);
    Gc::<Dict>::downcast(start).is_some_and(|map| {
        dict::len(map) == 0
            && dict::metadata(map).is_none()
            && super::is_proto_dict(rt, start)
            && super::proto_dict_proto(rt, start) == instances
    })
}

/// Whether `value` is a JS async generator object whose member lookups cannot take its
/// Python type's methods (`next`, `return`, `throw`, which `AsyncGenerator.prototype`
/// mirrors): it has own properties or a `[[Prototype]]` override, or its function's
/// `prototype` is not the untouched default. What the method caches guard per hit.
pub fn async_generator_customized(rt: &Rt, value: Value) -> bool {
    super::asyncfn::is_async_generator(rt, value) && !generator_default_start(rt, value)
}

/// The JS prototype of a generator instance; Python generator APIs remain untouched.
pub(super) fn instance_proto(rt: &Rt, value: Value) -> Option<Value> {
    if let Some(kind) = native_kind(rt, value) {
        return Some(native_proto::prototype_for(rt, kind, value));
    }
    if let Some(start) = generator_lookup_start(rt, value) {
        return Some(start);
    }
    if is_js_instance(rt, value, &JS_ASYNC_GENERATOR_TYPE) {
        return Some(generator_proto(rt, true));
    }
    if is_js_instance(rt, value, &JS_ITERATOR_TYPE) {
        return Some(super::state_rt(rt, &ITERATOR_PROTO));
    }
    is_generator(value).then(|| generator_proto(rt, false))
}

// ---------------------------------------------------------------------------------------
// GetIterator.
// ---------------------------------------------------------------------------------------

/// `GetIterator(value, sync)` for JS code: the Python iterator the VM steps.
///
/// # Errors
/// `TypeError` when `value` is not iterable, its `Symbol.iterator` is not a function or
/// returns a non-object; propagates the errors of the lookup and the call.
pub(crate) fn get_iter(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if value.is_tuple() || python_generator(value) {
        return container::iter(rt, value);
    }
    if value.is_none() || value.is_undefined() {
        return Err(not_iterable(rt, value));
    }
    let method = super::control::iterator_property(rt, value)?;
    let Some(method) = method.filter(|m| !m.is_undefined() && !m.is_none()) else {
        if method.is_none() && super::control::python_iteration_fallback(rt, value)
            && python_iterable(rt, value)
        {
            return container::iter(rt, value);
        }
        return Err(not_iterable(rt, value));
    };
    if !is_callable(rt, method) {
        return Err(type_error(rt, "Symbol.iterator is not a function"));
    }
    let iterator = call_this(rt, method, value, &[])?;
    open(rt, iterator)
}

/// Acquires the `yield*` delegate, respecting overridden `@@iterator` and `next`.
pub(super) fn yield_iterator(rt: &mut Rt, value: Value) -> PyResult<Value> {
    get_iter(rt, value)
}

/// The iterator the VM steps for the result of a `[Symbol.iterator]()` call.
fn open(rt: &mut Rt, iterator: Value) -> PyResult<Value> {
    if !is_js_object(iterator) {
        return Err(type_error(
            rt,
            "Result of the Symbol.iterator method is not an object",
        ));
    }
    if native_kind(rt, iterator).is_none() && (!is_generator(iterator) || python_generator(iterator))
        && python_iterator(rt, iterator)
    {
        return Ok(iterator);
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, iterator);
        let next = get_prop(rt, iterator, next_name(rt))?;
        make_record(rt, iterator, next)
    })
}

fn make_record(rt: &mut Rt, iterator: Value, next: Value) -> PyResult<Value> {
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, iterator);
        roots.set(1, next);
        let ty = registered(rt, &JS_ITERATOR_RECORD_TYPE)?;
        let record = instance::new(rt, ty)?;
        instance::set_field(rt, record, ITERATOR, iterator);
        instance::set_field(rt, record, NEXT, next);
        instance::set_field(rt, record, DONE, Value::FALSE);
        Ok(record)
    })
}

/// Whether `value` is a sync generator (JS or Python), iterated and closed natively.
fn is_generator(value: Value) -> bool {
    AnyGen::downcast(value).is_some_and(|g| g.kind() == GenKind::Generator)
}

fn python_generator(value: Value) -> bool {
    AnyGen::downcast(value).is_some_and(|g| g.kind() == GenKind::Generator
        && !g.func().code().has_flags(compiler::CodeFlags::JS))
}

/// Whether `value` is a Python iterator (a native `__next__`), stepped as is.
fn python_iterator(rt: &Rt, value: Value) -> bool {
    if !value.is_heap() || Gc::<Dict>::downcast(value).is_some() {
        return false;
    }
    let ty = rt.type_of(value);
    ty.iternext.get().is_some() || ty.slot(Slot::Next).is_some_and(|method| !method.is_none())
}

/// Whether `value` is a Python iterable without `Symbol.iterator`: its type defines
/// `__iter__`. Dicts are JS objects, never iterables of their keys.
fn python_iterable(rt: &Rt, value: Value) -> bool {
    if !value.is_heap() || Gc::<Dict>::downcast(value).is_some() {
        return false;
    }
    let ty = rt.type_of(value);
    ty.iternext.get().is_some() || ty.slot(Slot::Iter).is_some_and(|method| !method.is_none())
}

// ---------------------------------------------------------------------------------------
// The iterator record.
// ---------------------------------------------------------------------------------------

static RECORD_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(record_iter)),
    MethodDef::method("__next__", NativeFn::NoArgs(record_next)),
    // A delegating generator closes its `yield*` delegate through `close()`.
    MethodDef::method("close", NativeFn::NoArgs(record_close)),
];

fn record_iter(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn record_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    match record_step(rt, this)? {
        Some(item) => Ok(item),
        None => Err(rt.raise(Exc::StopIteration, ErrArg::Empty)),
    }
}

/// `close()`: the record's `IteratorClose` with a normal completion.
fn record_close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    close_now(vm_of(rt), this, true)?;
    Ok(Value::NONE)
}

/// `IteratorStepValue`: the next value, `None` once `done`. The record is over once a step
/// throws or finds `done`, so a later close leaves the iterator alone, as the spec does.
fn record_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    if instance::field(rt, this, DONE) == Value::TRUE {
        return Ok(None);
    }
    let iterator = instance::field(rt, this, ITERATOR);
    let next = instance::field(rt, this, NEXT);
    let step = advance(rt, iterator, next);
    if !matches!(step, Ok(Some(_))) {
        instance::set_field(rt, this, DONE, Value::TRUE);
    }
    step
}

/// The iterator object and `next` method of an iterator record from [`get_iter`] that is not
/// done yet; `None` for a finished record or any other iterator.
pub(super) fn record_parts(rt: &Rt, value: Value) -> Option<(Value, Value)> {
    (is_js_instance(rt, value, &JS_ITERATOR_RECORD_TYPE)
        && instance::field(rt, value, DONE) != Value::TRUE)
        .then(|| (instance::field(rt, value, ITERATOR), instance::field(rt, value, NEXT)))
}

/// Marks an iterator record finished (exhausted, failed or closed): closing it no longer
/// calls `return()`.
pub(super) fn finish_record(rt: &Rt, record: Value) {
    instance::set_field(rt, record, DONE, Value::TRUE);
}

/// One `next()` call and the checks of its result.
fn advance(rt: &mut Rt, iterator: Value, next: Value) -> PyResult<Option<Value>> {
    if !is_callable(rt, next) {
        return Err(type_error(rt, "iterator.next is not a function"));
    }
    let result = call_this(rt, next, iterator, &[])?;
    if !is_js_object(result) {
        return Err(not_an_object(rt, result));
    }
    let key = name(rt, "done")?;
    if js_truthy(get_prop(rt, result, key)?) {
        return Ok(None);
    }
    let key = name(rt, "value")?;
    get_prop(rt, result, key).map(Some)
}

// ---------------------------------------------------------------------------------------
// IteratorClose and AsyncIteratorClose.
// ---------------------------------------------------------------------------------------

static JS_CLOSE_ITERATOR: MethodDef = MethodDef::method(
    "_js_close_iterator",
    NativeFn::Positional {
        min: 3,
        max: 3,
        f: js_close_iterator,
    },
).with_trace(trace_close_iterator);

fn trace_close_iterator(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[iterator, _, mode] = args else { return None; };
    if !names.is_none() || mode != Value::FALSE || !super::protos::is_array_iterator(rt, iterator) {
        return None;
    }
    if instance::field(rt, iterator, super::protos::ARRAY_ITER_SOURCE).is_none()
        || (super::native_expando_storage(rt, iterator).is_none()
            && super::control::array_iterator_close_absent(rt))
    {
        return Some(Ok(Value::UNDEFINED));
    }
    None
}

/// `JsCloseIterator(iterator, pending, async)`: `undefined` once closed (or with nothing to
/// close or await), else, async, the promise to await.
fn js_close_iterator(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = trace_close_iterator(rt, Value::NONE, args, Value::NONE) {
        return result;
    }
    let vm = vm_of(rt);
    let iterator = args[0];
    let pending = !args[1].is_undefined() && !is_return_signal(&vm.rt, args[1]);
    if args[2] == Value::TRUE {
        return close_async(vm, iterator, pending);
    }
    close_sync(vm, iterator, pending)?;
    Ok(Value::UNDEFINED)
}

/// `IteratorClose` of an iterator from [`get_iter`], as `JsCloseIterator(iterator, pending,
/// false)`: under a `pending` throw the close errors are dropped unless uncatchable.
///
/// # Errors
/// The close's errors (only uncatchable ones under a pending throw).
pub(super) fn close_sync(vm: &mut VmThread, iterator: Value, pending: bool) -> PyResult<()> {
    let outcome = close_now(vm, iterator, !pending);
    absorb(vm, outcome, pending)
}

/// A close outcome under a pending throw: its error is dropped unless uncatchable
/// (`KeyboardInterrupt`, `SystemExit`, the generator signals), which replaces the throw.
fn absorb<T: Default>(vm: &mut VmThread, outcome: PyResult<T>, pending: bool) -> PyResult<T> {
    match outcome {
        Err(raised) if pending => {
            let exception = vm.rt.exception_value();
            if asyncfn::is_uncatchable(&vm.rt, exception) {
                return Err(raised);
            }
            vm.rt.clear_exception();
            Ok(T::default())
        }
        outcome => outcome,
    }
}

/// The synchronous `IteratorClose` of an iterator from [`get_iter`]; `check_result` is false
/// under a pending throw, whose close result is never inspected.
fn close_now(vm: &mut VmThread, iterator: Value, check_result: bool) -> PyResult<()> {
    if super::control::is_loop_iterator(&vm.rt, iterator) {
        return super::control::bind_close(&mut vm.rt, iterator);
    }
    if is_js_instance(&vm.rt, iterator, &JS_ITERATOR_RECORD_TYPE) {
        if instance::field(&vm.rt, iterator, DONE) == Value::TRUE {
            return Ok(());
        }
        instance::set_field(&vm.rt, iterator, DONE, Value::TRUE);
        let inner = instance::field(&vm.rt, iterator, ITERATOR);
        return close_object(&mut vm.rt, inner, check_result);
    }
    if let Some(object) = AnyGen::downcast(iterator) {
        if object.kind() == GenKind::Generator {
            generator::close(vm, object)?;
        }
        return Ok(());
    }
    if python_iterator(&vm.rt, iterator) {
        return Ok(());
    }
    close_object(&mut vm.rt, iterator, check_result)
}

/// `IteratorClose` of a JS iterator object: its `return()`, whose result must be an object.
fn close_object(rt: &mut Rt, iterator: Value, check_result: bool) -> PyResult<()> {
    match call_return(rt, iterator)? {
        Some(result) if check_result && !is_js_object(result) => Err(not_an_object(rt, result)),
        _ => Ok(()),
    }
}

/// `GetMethod(iterator, "return")` and its call: `None` when there is no `return`.
fn call_return(rt: &mut Rt, iterator: Value) -> PyResult<Option<Value>> {
    let key = name(rt, "return")?;
    let method = get_prop(rt, iterator, key)?;
    if method.is_undefined() || method.is_none() {
        return Ok(None);
    }
    if !is_callable(rt, method) {
        return Err(type_error(rt, "iterator.return is not a function"));
    }
    call_this(rt, method, iterator, &[]).map(Some)
}

/// `AsyncIteratorClose` of an iterator from `JsGetAsyncIterator`.
fn close_async(vm: &mut VmThread, iterator: Value, pending: bool) -> PyResult<Value> {
    if let Some(inner) = asyncfn::from_sync_iterator(&vm.rt, iterator) {
        // `%AsyncFromSyncIteratorPrototype%.return`: the sync close, reported by a promise.
        let outcome = close_now(vm, inner, !pending);
        let target = promise::new_promise(vm)?;
        match absorb(vm, outcome, pending) {
            Ok(()) => promise::fulfill(vm, target, Value::UNDEFINED)?,
            Err(_) => {
                let reason = promise::caught(vm)?;
                promise::reject(vm, target, reason)?;
            }
        }
        return Ok(target);
    }
    if let Some(object) = AnyGen::downcast(iterator) {
        if object.kind() != GenKind::AsyncGenerator || object.state() == GenState::Finished {
            return Ok(Value::UNDEFINED);
        }
        // A Python async generator: `aclose()`, its outcome awaited.
        let outcome = aclose(vm, iterator);
        return match absorb(vm, outcome, pending)? {
            Some(awaited) if pending => then(vm, awaited, &CLOSE_SETTLED, Some(&CLOSE_SETTLED)),
            Some(awaited) => then(vm, awaited, &CLOSE_SETTLED, None),
            None => Ok(Value::UNDEFINED),
        };
    }
    if !is_js_instance(&vm.rt, iterator, &JS_ASYNC_GENERATOR_TYPE)
        && (python_iterator(&vm.rt, iterator) || python_async_iterator(&vm.rt, iterator))
    {
        return Ok(Value::UNDEFINED);
    }
    let outcome = match call_return(&mut vm.rt, iterator) {
        Ok(Some(result)) => asyncfn::to_promise(vm, result).map(Some),
        outcome => outcome,
    };
    match absorb(vm, outcome, pending)? {
        Some(awaited) if pending => then(vm, awaited, &CLOSE_SETTLED, Some(&CLOSE_SETTLED)),
        Some(awaited) => then(vm, awaited, &CLOSE_CHECKED, None),
        None => Ok(Value::UNDEFINED),
    }
}

/// Whether `value` is a Python async iterator (a native `__anext__`), which has nothing to
/// close.
fn python_async_iterator(rt: &Rt, value: Value) -> bool {
    value.is_heap()
        && Gc::<Dict>::downcast(value).is_none()
        && rt
            .type_of(value)
            .slot(Slot::ANext)
            .is_some_and(|method| !method.is_none())
}

/// `agen.aclose()` as a promise.
fn aclose(vm: &mut VmThread, iterator: Value) -> PyResult<Option<Value>> {
    let key = name(&mut vm.rt, "aclose")?;
    let method = attribute::getattr(&mut vm.rt, iterator, key)?;
    let awaitable = call::call(&mut vm.rt, method, &[], Value::NONE)?;
    asyncfn::to_promise(vm, awaitable).map(Some)
}

/// `awaited.then(on_ok, on_err)` through the original `Promise.prototype.then`; a missing
/// `on_err` passes a rejection through.
fn then(
    vm: &mut VmThread,
    awaited: Value,
    on_ok: &'static MethodDef,
    on_err: Option<&'static MethodDef>,
) -> PyResult<Value> {
    let on_ok = descr::new_native_function(&mut vm.rt, on_ok, Value::NONE)?;
    let on_err = match on_err {
        Some(def) => descr::new_native_function(&mut vm.rt, def, Value::NONE)?,
        None => Value::UNDEFINED,
    };
    let native_then = vm.state(&NATIVE_THEN_KEY);
    call::call(
        &mut vm.rt,
        native_then,
        &[awaited, on_ok, on_err],
        Value::NONE,
    )
}

static CLOSE_CHECKED: MethodDef = MethodDef::method(
    "closeChecked",
    NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: close_checked,
    },
);
static CLOSE_SETTLED: MethodDef = MethodDef::method(
    "closeSettled",
    NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: close_settled,
    },
);

/// The awaited `return()` result of a close with no pending throw: it must be an object.
fn close_checked(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let result = arg(args, 0);
    if is_js_object(result) {
        return Ok(Value::UNDEFINED);
    }
    Err(not_an_object(rt, result))
}

/// An awaited outcome that decides nothing.
fn close_settled(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::UNDEFINED)
}

// ---------------------------------------------------------------------------------------
// Errors.
// ---------------------------------------------------------------------------------------

/// `TypeError: x is not iterable`.
fn not_iterable(rt: &mut Rt, value: Value) -> objects::Raised {
    let shown = shown(rt, value);
    type_error(rt, format_args!("{shown} is not iterable"))
}

/// `TypeError: Iterator result x is not an object`.
fn not_an_object(rt: &mut Rt, value: Value) -> objects::Raised {
    let shown = shown(rt, value);
    type_error(rt, format_args!("Iterator result {shown} is not an object"))
}

/// A short description of `value` that runs no user code.
fn shown(rt: &mut Rt, value: Value) -> String {
    if symbols::is_symbol(rt, value) {
        return "symbol".into();
    }
    if is_js_object(value) {
        return if is_callable(rt, value) {
            "function"
        } else {
            "object"
        }
        .into();
    }
    to_text(rt, value).unwrap_or_else(|_| {
        rt.clear_exception();
        String::new()
    })
}
