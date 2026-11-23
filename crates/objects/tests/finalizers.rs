//! Finalization with real collections (Phase 7): `__del__` registration and dispatch, CPython's
//! rules for `__del__` added later and `__class__` assignment, resurrection, unraisable
//! reports, PEP 688 buffer release, and the weak table's interaction with resurrection and
//! minor collections. Run once normally and once with `X2_GC_STRESS=1`.

mod support;

use std::cell::{Cell, RefCell};

use abi::Value;
use objects::attribute::{delattr, setattr};
use objects::call::call;
use objects::dict::{self, Dict};
use objects::finalize::finalize;
use objects::list::{self, List};
use objects::typeops::{self, StaticTypeSpec};
use objects::weakref::{self, WeakKind, WeakRef};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, buffer, bytes, descr,
    instance, set, string, tuple,
};
use support::{Runtime, collect, describe_pending, scrub_stack, stress_mode};

thread_local! {
    /// Hidden bits of every object whose recording `__del__` ran, in order.
    static DELETED: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    /// Calls of the class-attribute recorder (a builtin function: it receives no `self`).
    static CALLS: RefCell<usize> = const { RefCell::new(0) };
    /// `(exception type, message)` per unraisable report.
    static UNRAISABLE: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

/// XOR mask that hides object bits from the conservative stack scan.
const HIDE: u64 = 0x5555_5555_5555_5555;

/// `bits` of `value`, hidden.
const fn hide(value: Value) -> u64 {
    value.to_bits() ^ HIDE
}

/// Unwraps `result`, panicking with the pending exception.
#[track_caller]
fn ok<T>(rt: &Rt, result: PyResult<T>) -> T {
    result.unwrap_or_else(|_| panic!("unexpected exception: {}", describe_pending(rt)))
}

/// A recording `__del__`.
#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
fn record_del(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    DELETED.with(|deleted| deleted.borrow_mut().push(hide(this)));
    Ok(Value::NONE)
}

/// A `__del__` that records and resurrects `self` into the list in its type's `native_data`.
fn resurrecting_del(rt: &mut Rt, this: Value) -> PyResult<Value> {
    record_del(rt, this)?;
    if let Some(keep) = Gc::<List>::downcast(rt.type_of(this).native_data.get()) {
        list::append(rt, keep, this)?;
    }
    Ok(Value::NONE)
}

/// A `__del__` that raises.
fn failing_del(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::ValueError, "boom"))
}

/// A builtin function used as a class attribute; counts calls.
#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
fn count_call(_rt: &mut Rt, _self: Value, _args: &[Value]) -> PyResult<Value> {
    CALLS.with(|calls| *calls.borrow_mut() += 1);
    Ok(Value::NONE)
}

/// A builtin function used as `__buffer__`: returns a view of fresh bytes.
fn export_buffer(rt: &mut Rt, _self: Value, _args: &[Value]) -> PyResult<Value> {
    let data = bytes::from_bytes(rt, b"ab")?;
    buffer::memoryview(rt, data)
}

/// Records unraisable reports.
fn record_unraisable(rt: &mut Rt, exception: Value, object: Value, message: &str) {
    assert!(object.is_none(), "deallocator errors report no object");
    let name = rt.type_name(exception).to_string();
    UNRAISABLE.with(|reports| reports.borrow_mut().push((name, message.to_owned())));
}

static RECORDING: &[MethodDef] = &[MethodDef::method("__del__", NativeFn::NoArgs(record_del))];
static RESURRECTING: &[MethodDef] = &[MethodDef::method(
    "__del__",
    NativeFn::NoArgs(resurrecting_del),
)];
static FAILING: &[MethodDef] = &[MethodDef::method("__del__", NativeFn::NoArgs(failing_del))];
static COUNTER: MethodDef = MethodDef::method(
    "counter",
    NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: count_call,
    },
);
static EXPORTER: MethodDef = MethodDef::method(
    "exporter",
    NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: export_buffer,
    },
);

/// A static native type with `fields` fields and the given namespace.
fn static_type(rt: &mut Rt, methods: &'static [MethodDef], fields: u16) -> Gc<Type> {
    let spec = StaticTypeSpec {
        name: "Finalizable",
        module: "test",
        doc: None,
        layout: instance::layout(fields),
        flags: TypeFlags::NONE,
        methods,
    };
    let ty = typeops::new_static_type(rt, &spec, &[]);
    ok(rt, ty)
}

/// `type(name, (base,), {key: value, …})`: a heap class.
fn heap_class(rt: &mut Rt, name: &str, base: BuiltinType, attributes: &[(&str, Value)]) -> Value {
    abi::rooted(rt, 4, |rt, slots| {
        let built = (|| {
            slots.set(0, string::from_str(rt, name)?);
            let base = rt.ty(base).value(rt);
            slots.set(1, tuple::from_slice(rt, &[base])?);
            slots.set(2, dict::new(rt)?);
            let namespace = Gc::<Dict>::downcast(slots[2]).expect("a dict");
            for &(key, value) in attributes {
                let key = string::from_str(rt, key)?;
                dict::setitem(rt, namespace, key, value)?;
            }
            let metatype = rt.ty(BuiltinType::Type).value(rt);
            call(rt, metatype, &slots[..3], Value::NONE)
        })();
        ok(rt, built)
    })
}

/// A builtin function object for `def`.
fn function(rt: &mut Rt, def: &'static MethodDef) -> Value {
    let function = descr::new_native_function(rt, def, Value::NONE);
    ok(rt, function)
}

/// Creates an unreachable instance of `class` (a type value) and returns its hidden bits.
#[inline(never)]
fn garbage(rt: &mut Rt, class: Value) -> u64 {
    let object = call(rt, class, &[], Value::NONE);
    hide(ok(rt, object))
}

/// Creates an unreachable instance of the static type `ty` and returns its hidden bits.
#[inline(never)]
fn garbage_instance(rt: &mut Rt, ty: Gc<Type>) -> u64 {
    let object = instance::new(rt, ty);
    hide(ok(rt, object))
}

/// Pops and finalizes every queued object; returns how many.
fn service(rt: &mut Rt) -> usize {
    let mut count = 0;
    while let Some(object) = rt.heap_mut().pop_finalizer() {
        finalize(rt, object);
        assert!(!rt.is_pending(), "finalize leaves nothing pending");
        count += 1;
    }
    count
}

/// Recorded `__del__` calls, emptied.
fn deleted() -> Vec<u64> {
    DELETED.with(|deleted| deleted.take())
}

/// Recorded builtin-function calls, reset.
fn calls() -> usize {
    CALLS.with(|calls| calls.replace(0))
}

/// A fresh runtime with empty records.
fn runtime() -> Runtime {
    deleted();
    calls();
    UNRAISABLE.with(|reports| reports.borrow_mut().clear());
    Runtime::new()
}

#[test]
fn del_runs_once_after_the_collection_that_finds_the_object_dead() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let ty = static_type(rt, RECORDING, 0);
    assert!(ty.has_flags(TypeFlags::HAS_FINALIZER));
    let hidden = garbage_instance(rt, ty);
    assert!(deleted().is_empty(), "nothing runs before a collection");
    collect(rt);
    assert!(rt.heap().finalizers_pending() >= 1);
    service(rt);
    assert_eq!(deleted(), [hidden]);
    collect(rt);
    service(rt);
    assert!(deleted().is_empty(), "finalized once");
}

#[test]
fn a_resurrected_object_lives_on_and_is_not_finalized_again() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let ty = static_type(rt, RESURRECTING, 0);
    let keep = list::from_slice(rt, &[]);
    let keep = ok(rt, keep);
    ty.native_data.set(rt, ty, keep);
    let hidden = garbage_instance(rt, ty);
    collect(rt);
    service(rt);
    assert_eq!(deleted(), [hidden]);
    let keep = Gc::<List>::downcast(ty.native_data.get()).expect("the list");
    assert_eq!(list::len(keep), 1, "resurrected");
    assert_eq!(list::item_at(keep, 0).map(hide), Some(hidden));
    collect(rt);
    service(rt);
    assert_eq!(list::len(keep), 1, "still alive");
    let fresh = list::from_slice(rt, &[]);
    let fresh = ok(rt, fresh);
    ty.native_data.set(rt, ty, fresh);
    collect(rt);
    service(rt);
    assert!(deleted().is_empty(), "never finalized twice");
}

#[test]
fn a_failing_del_is_reported_as_unraisable() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    rt.set_unraisable_hook(record_unraisable);
    let ty = static_type(rt, FAILING, 0);
    garbage_instance(rt, ty);
    collect(rt);
    service(rt);
    let reports = UNRAISABLE.with(|reports| reports.take());
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].0, "ValueError");
    assert!(
        reports[0]
            .1
            .starts_with("Exception ignored while calling deallocator "),
        "{}",
        reports[0].1
    );
}

#[test]
fn heap_subclasses_of_builtins_with_del_are_finalized() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let counter = function(rt, &COUNTER);
    let class = heap_class(rt, "L", BuiltinType::List, &[("__del__", counter)]);
    garbage(rt, class);
    let class = heap_class(rt, "D", BuiltinType::Dict, &[("__del__", counter)]);
    garbage(rt, class);
    collect(rt);
    service(rt);
    assert_eq!(calls(), 2);
}

#[test]
fn del_added_to_a_class_later_is_honoured_for_live_instances_only() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let class = heap_class(rt, "C", BuiltinType::Object, &[]);
    add_del_while_an_instance_lives(rt, class);
    collect(rt);
    service(rt);
    assert_eq!(calls(), 1, "the live instance is finalized once it dies");
}

/// Adds the counting `__del__` to `class` while one instance of it is rooted and another
/// already dead, checks that the dead one is not finalized, then drops the live one. In the
/// test's own frame the inline root slot still held the instance at the final collection
/// (a release build need not keep the last store of `None` to a slot that dies right
/// after), and the conservative scan kept it alive; here that slot is dead stack once this
/// returns, which the next collection scrubs.
#[inline(never)]
fn add_del_while_an_instance_lives(rt: &mut Rt, class: Value) {
    abi::rooted(rt, 1, |rt, slots| {
        let live = call(rt, class, &[], Value::NONE);
        slots.set(0, ok(rt, live));
        garbage(rt, class);
        // The collection `register_instances` runs scans the native stack conservatively:
        // clear the dead frame's words so no stale copy keeps the dropped instance alive.
        scrub_stack();
        let counter = function(rt, &COUNTER);
        let name = string::from_str(rt, "__del__");
        let name = ok(rt, name);
        let result = setattr(rt, class, name, counter);
        ok(rt, result);
        collect(rt);
        service(rt);
        assert_eq!(
            calls(),
            0,
            "the instance that died earlier is not finalized"
        );
        slots.set(0, Value::NONE);
    });
}

#[test]
fn a_del_deleted_from_the_class_is_not_called() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let counter = function(rt, &COUNTER);
    let class = heap_class(rt, "E", BuiltinType::Object, &[("__del__", counter)]);
    garbage(rt, class);
    let name = string::from_str(rt, "__del__");
    let name = ok(rt, name);
    let result = delattr(rt, class, name);
    ok(rt, result);
    collect(rt);
    let popped = service(rt);
    assert!(popped >= 1, "the registered object is still queued");
    assert_eq!(calls(), 0);
}

/// Creates an instance of `from`, sets its `__class__` to `to`, and drops it.
#[inline(never)]
fn reclassified_garbage(rt: &mut Rt, from: Value, to: Value) {
    let object = call(rt, from, &[], Value::NONE);
    let object = ok(rt, object);
    let name = string::from_str(rt, "__class__");
    let name = ok(rt, name);
    let result = setattr(rt, object, name, to);
    ok(rt, result);
}

#[test]
fn class_assignment_to_a_class_with_del_is_honoured() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let counter = function(rt, &COUNTER);
    let plain = heap_class(rt, "F", BuiltinType::Object, &[]);
    let finalizable = heap_class(rt, "G", BuiltinType::Object, &[("__del__", counter)]);
    reclassified_garbage(rt, plain, finalizable);
    collect(rt);
    service(rt);
    assert_eq!(calls(), 1);
}

/// A weak-reference type, as `_weakref.ref` creates it.
fn ref_type(rt: &mut Rt) -> Gc<Type> {
    let spec = StaticTypeSpec {
        name: "ref",
        module: "test",
        doc: None,
        layout: weakref::layout(),
        flags: TypeFlags::NONE,
        methods: &[],
    };
    let ty = typeops::new_static_type(rt, &spec, &[]);
    ok(rt, ty)
}

/// A finalizable holder whose only field is a weak reference to a set; all unreachable.
#[inline(never)]
fn holder_of_weakref(rt: &mut Rt, holder: Gc<Type>, reference: Gc<Type>) {
    let built = (|| {
        let target = set::new(rt)?;
        let object = instance::new(rt, holder)?;
        let weak = weakref::allocate(rt, reference, target, Value::NONE, WeakKind::BasicRef)?;
        let weak = weak.value(rt);
        rt.fields(object).expect("instance fields").set(rt, 0, weak);
        Ok(())
    })();
    ok(rt, built);
}

#[test]
fn a_dead_weakref_resurrected_by_a_finalizer_has_no_target() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let holder = static_type(rt, RECORDING, 1);
    let reference = ref_type(rt);
    holder_of_weakref(rt, holder, reference);
    collect(rt);
    let mut checked = 0;
    while let Some(object) = rt.heap_mut().pop_finalizer() {
        // SAFETY: `object` was just popped and is held in this frame.
        let value = unsafe { rt.box_object(object) };
        if rt.type_of(value) == holder {
            let weak = rt.fields(value).expect("instance fields").get(0);
            let weak = Gc::<WeakRef>::downcast(weak).expect("the weak reference");
            assert_eq!(weak.target(), None, "cleared before resurrection");
            checked += 1;
        }
        finalize(rt, object);
    }
    assert_eq!(checked, 1);
    assert_eq!(weakref::stats(rt).references, 0);
}

/// A young referent with a weak reference stored in `slot`; the referent is unreachable.
#[inline(never)]
fn young_weakref(rt: &mut Rt, reference: Gc<Type>, slot: &Cell<Value>) {
    let built = (|| {
        let target = set::new(rt)?;
        weakref::allocate(rt, reference, target, Value::NONE, WeakKind::BasicRef)
    })();
    slot.set(ok(rt, built).value(rt));
}

#[test]
fn minor_collections_sweep_the_weak_table() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let reference = ref_type(rt);
    abi::rooted(rt, 1, |rt, slots| {
        young_weakref(rt, reference, &slots.cells()[0]);
        if stress_mode() {
            // Every allocation collected, so the referent is old: only a major frees it.
            collect(rt);
        } else {
            scrub_stack();
            rt.heap_mut().collect_young();
        }
        let weak = Gc::<WeakRef>::downcast(slots[0]).expect("the weak reference");
        assert_eq!(weak.target(), None);
    });
}

/// Creates a view of an instance of the Python exporter `class`; everything unreachable.
#[inline(never)]
fn dropped_view(rt: &mut Rt, class: Value) {
    let built = (|| {
        let exporter = call(rt, class, &[], Value::NONE)?;
        buffer::memoryview(rt, exporter)
    })();
    ok(rt, built);
}

#[test]
fn a_dropped_view_of_a_python_exporter_releases_its_buffer() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let exporter = function(rt, &EXPORTER);
    let release = function(rt, &COUNTER);
    let class = heap_class(
        rt,
        "Exporter",
        BuiltinType::Object,
        &[("__buffer__", exporter), ("__release_buffer__", release)],
    );
    dropped_view(rt, class);
    assert_eq!(calls(), 0);
    collect(rt);
    service(rt);
    assert_eq!(calls(), 1, "__release_buffer__ ran once");
}

#[test]
fn objects_without_a_finalizer_are_not_registered() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let class = heap_class(rt, "Plain", BuiltinType::Object, &[]);
    garbage(rt, class);
    collect(rt);
    assert_eq!(rt.heap().finalizers_pending(), 0);
}
