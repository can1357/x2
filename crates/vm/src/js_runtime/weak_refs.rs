//! JS `WeakRef` and `FinalizationRegistry` (ECMA-262 §26.1, §26.2) on x2's collector.
//!
//! Both are static classes whose instances keep a native payload in trailing field
//! [`STORAGE`]. The payloads are weak-key objects (`NativeObject::WEAK_KEYS`): the collector
//! does not mark through their targets and calls `sweep_dead_entries` once marking drains,
//! before a dead target's slot can hold a new object.
//!
//! - A [`Target`] clears its target in the collection that frees it; `deref` then answers
//!   `undefined`. Bun keeps no `[[KeptAlive]]` list: a target unreachable apart from its
//!   `WeakRef` goes in the next collection, even within the job that created it.
//! - A [`Cells`] table moves the held value of each collected target into its pending list
//!   (the held values and the cleanup callback stay strong). The sweep bumps
//!   [`CLEANUP_EPOCH`]; the JS host ([`schedule_cleanups`], called from its event loop) then
//!   queues one job per registry with pending held values, which calls the callback with
//!   each of them. Registries are found through the per-interpreter [`Registries`] list,
//!   which holds them weakly: an unreachable registry's callbacks never run.

use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU64, Ordering};

use abi::Value;
use gc::{Liveness, Tracer};
use objects::dict::Dict;
use objects::native::{self, NativeObject};
use objects::typeobj::Type;
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet, TypeFlags,
    descr, instance, list, object_of, tuple, typeops,
};

use super::host::{self, Job, JobKind};
use super::{
    call_this, is_callable, is_js_instance, new_str, put, registered, state_rt, symbols, type_error,
    type_namespace, vm_of, weak_collections,
};
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;

/// JS `WeakRef`.
static JS_WEAK_REF_TYPE: TypeKey = TypeKey::new("WeakRef");
/// JS `FinalizationRegistry`.
static JS_FINALIZATION_REGISTRY_TYPE: TypeKey = TypeKey::new("FinalizationRegistry");
/// The payload type of a `WeakRef`.
static TARGET_TYPE: TypeKey = TypeKey::new("js.WeakRefTarget");
/// The payload type of a `FinalizationRegistry`.
static CELLS_TYPE: TypeKey = TypeKey::new("js.FinalizationCells");
/// The payload type of the per-interpreter registry list.
static REGISTRIES_TYPE: TypeKey = TypeKey::new("js.FinalizationRegistries");
/// The interpreter's [`Registries`], created with its first registry.
static REGISTRIES: StateKey = StateKey::new("js.FinalizationRegistry.registries");
/// The native function a cleanup job calls with its registry.
static CLEANUP_FUNCTION: StateKey = StateKey::new("js.FinalizationRegistry.cleanup");

/// The field of a `WeakRef` or `FinalizationRegistry` holding its payload.
const STORAGE: u32 = 0;
/// The field of a `FinalizationRegistry` holding its cleanup callback.
const CALLBACK: u32 = 1;

/// Bumped by every sweep that leaves a registry with pending held values.
static CLEANUP_EPOCH: AtomicU64 = AtomicU64::new(0);

/// A `WeakRef`'s target, `undefined` once collected.
struct Target {
    target: Cell<Value>,
}

// SAFETY: the only GC edge is the weak target, which `trace` leaves out; the sweep only
// reads its liveness and clears it; dropping frees nothing.
unsafe impl NativeObject for Target {
    const WEAK_KEYS: bool = true;

    fn sweep_dead_entries(&self, liveness: &Liveness<'_>) {
        let target = self.target.get();
        if target.is_heap() && !liveness.is_live(target) {
            self.target.set(Value::UNDEFINED);
        }
    }
}

/// One `register` call: its weak target and unregister token, its strong held value.
struct Record {
    target: Value,
    held: Value,
    /// `undefined` when registered without a token or once the token was collected.
    token: Value,
}

/// A `FinalizationRegistry`'s live cells and the held values of collected targets.
#[derive(Default)]
struct Cells {
    records: RefCell<Vec<Record>>,
    pending: RefCell<Vec<Value>>,
}

// SAFETY: `trace` reports the held values (strong edges); targets and tokens are weak, and
// the sweep only reads their liveness, moves held values to `pending` and clears dead
// tokens. Stores run the owner's barrier; no GC allocation happens while a borrow is held.
unsafe impl NativeObject for Cells {
    const WEAK_KEYS: bool = true;

    fn trace(&self, tracer: &mut Tracer) {
        for record in self.records.borrow().iter() {
            tracer.value(record.held);
        }
        tracer.values(&self.pending.borrow());
    }

    fn sweep_dead_entries(&self, liveness: &Liveness<'_>) {
        let mut records = self.records.borrow_mut();
        let mut pending = self.pending.borrow_mut();
        let before = pending.len();
        records.retain_mut(|record| {
            if !liveness.is_live(record.target) {
                pending.push(record.held);
                return false;
            }
            if record.token.is_heap() && !liveness.is_live(record.token) {
                record.token = Value::UNDEFINED;
            }
            true
        });
        if pending.len() != before {
            CLEANUP_EPOCH.fetch_add(1, Ordering::Release);
        }
    }

    fn external_bytes(&self) -> usize {
        self.records.borrow().capacity() * size_of::<Record>() + self.pending.borrow().capacity() * size_of::<Value>()
    }
}

/// The interpreter's live registries, held weakly, and the cleanup epoch it last handled.
#[derive(Default)]
struct Registries {
    registries: RefCell<Vec<Value>>,
    seen: Cell<u64>,
}

// SAFETY: the registries are weak entries the sweep drops when dead; stores run the owner's
// barrier; no GC allocation happens while a borrow is held.
unsafe impl NativeObject for Registries {
    const WEAK_KEYS: bool = true;

    fn sweep_dead_entries(&self, liveness: &Liveness<'_>) {
        self.registries.borrow_mut().retain(|&registry| liveness.is_live(registry));
    }

    fn external_bytes(&self) -> usize {
        self.registries.borrow().capacity() * size_of::<Value>()
    }
}

/// Weak fields left out of strong tracing, for post-collection heap snapshots.
pub(crate) fn visit_profile_targets(owner: Value, mut visit: impl FnMut(Value)) {
    if let Some(target) = native::get::<Target>(&owner) {
        visit(target.target.get());
    } else if let Some(cells) = native::get::<Cells>(&owner) {
        for record in cells.records.borrow().iter() {
            visit(record.target);
            visit(record.token);
        }
    } else if let Some(registries) = native::get::<Registries>(&owner) {
        for &registry in registries.registries.borrow().iter() {
            visit(registry);
        }
    }
}

/// The barrier and memory accounting after a store into the payload `owner`.
fn stored<T: NativeObject>(rt: &mut Rt, owner: Value) {
    if let Some(object) = object_of(owner) {
        rt.barrier_object(object);
    }
    native::sync_external::<T>(rt, &owner);
}

/// Creates the payload types, `WeakRef` and `FinalizationRegistry`, and adds the two
/// classes to the JS globals. Runs after the well-known symbols exist.
///
/// # Errors
/// Propagates type-creation and allocation failures.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let base = rt.ty(BuiltinType::Object);
    for (key, name) in [
        (&TARGET_TYPE, "WeakRefTarget"),
        (&CELLS_TYPE, "FinalizationCells"),
        (&REGISTRIES_TYPE, "FinalizationRegistries"),
    ] {
        let ty = typeops::new_static_type(
            rt,
            &typeops::StaticTypeSpec {
                name,
                module: "js",
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods: &[],
            },
            &[base],
        )?;
        vm_of(rt).register_type(key, ty);
    }
    let tag_key = symbols::to_string_tag(rt);
    for (key, name, methods, fields) in [
        (&JS_WEAK_REF_TYPE, "WeakRef", WEAK_REF_METHODS, 1),
        (&JS_FINALIZATION_REGISTRY_TYPE, "FinalizationRegistry", REGISTRY_METHODS, 2),
    ] {
        let mut layout = base.layout();
        layout.fields += fields;
        let ty = super::native_expando::new_type(
            rt,
            &typeops::StaticTypeSpec { name, module: "js", doc: None, layout, flags: TypeFlags::BASE_TYPE, methods },
            &[base],
        )?;
        vm_of(rt).register_type(key, ty);
        let tag = new_str(rt, name)?;
        objects::dict::setitem(rt, type_namespace(ty), tag_key, tag)?;
        put(rt, globals, name, ty.value(rt))?;
    }
    Ok(())
}

/// `new WeakRef(target)` and `new FinalizationRegistry(callback)` of the classes
/// themselves; `None` for other constructors. (Subclasses allocate through `__new__` and
/// initialize through `super(...)`.)
/// Whether [`construct`] constructs `new class(...)` (`WeakRef` or `FinalizationRegistry`).
pub(super) fn constructs(rt: &Rt, class: Gc<Type>) -> bool {
    super::type_rt(rt, &JS_WEAK_REF_TYPE) == Some(class) || super::type_rt(rt, &JS_FINALIZATION_REGISTRY_TYPE) == Some(class)
}

pub(super) fn construct(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(class) = Gc::<Type>::downcast(ctor) else { return Ok(None) };
    let init: fn(&mut Rt, Value, &[Value]) -> PyResult<Value> = if super::type_rt(rt, &JS_WEAK_REF_TYPE) == Some(class) {
        weak_ref_init
    } else if super::type_rt(rt, &JS_FINALIZATION_REGISTRY_TYPE) == Some(class) {
        registry_init
    } else {
        return Ok(None);
    };
    let object = instance::new(rt, class)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        init(rt, object, args)?;
        Ok(Some(roots[0]))
    })
}

/// `__new__`: a subclass's instance (its payload set by `super(...)`); the classes
/// themselves must be called with `new`.
fn weak_new(rt: &mut Rt, cls: Value, _: &[Value]) -> PyResult<Value> {
    let Some(class) = Gc::<Type>::downcast(cls) else {
        return Err(type_error(rt, "expected a class as first argument to __new__"));
    };
    for (key, name) in [(&JS_WEAK_REF_TYPE, "WeakRef"), (&JS_FINALIZATION_REGISTRY_TYPE, "FinalizationRegistry")] {
        if super::type_rt(rt, key) == Some(class) {
            return Err(type_error(rt, format_args!("calling {name} constructor without new is invalid")));
        }
    }
    instance::new(rt, class)
}

/// Whether `value` can be a weak target or token: an object or a symbol not made by
/// `Symbol.for`.
fn can_be_held_weakly(value: Value) -> bool {
    weak_collections::can_be_held_weakly(value)
}

// ---------------------------------------------------------------------------------------
// WeakRef.
// ---------------------------------------------------------------------------------------

static DEREF_SIG: NativeSig = NativeSig {
    entry: deref_entry as *const (),
    thread: true,
    args: &[SigArg::Value],
    ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};

static WEAK_REF_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: weak_new }),
    MethodDef::method("__init__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: weak_ref_init }),
    MethodDef::method("deref", NativeFn::JsNoArgs(weak_ref_deref)).with_sig(&DEREF_SIG),
];

/// `WeakRef(target)` on an allocated instance (also `super(target)` of a subclass).
fn weak_ref_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let target = super::arg(args, 0);
    if !can_be_held_weakly(target) {
        return Err(type_error(rt, "First argument to WeakRef should be an object or a non-registered symbol"));
    }
    let ty = registered(rt, &TARGET_TYPE)?;
    let payload = native::alloc(rt, ty, Target { target: Cell::new(target) })?;
    stored::<Target>(rt, payload);
    instance::set_field(rt, this, STORAGE, payload);
    Ok(Value::NONE)
}

fn weak_ref_deref(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let payload = is_js_instance(rt, this, &JS_WEAK_REF_TYPE).then(|| instance::field(rt, this, STORAGE));
    let Some(target) = payload.as_ref().and_then(native::get::<Target>) else {
        return Err(type_error(rt, "Called WeakRef function on a non-WeakRef object"));
    };
    Ok(target.target.get())
}

extern "C" fn deref_entry(th: *mut abi::Thread, this: Value) -> Value {
    // SAFETY: compiled code calls typed entries with the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    weak_ref_deref(rt, this).unwrap_or(Value::ERR)
}

// ---------------------------------------------------------------------------------------
// FinalizationRegistry.
// ---------------------------------------------------------------------------------------

static REGISTER_SIG: NativeSig = NativeSig {
    entry: register_entry as *const (),
    thread: true,
    args: &[SigArg::Value, SigArg::Value, SigArg::Value, SigArg::Value],
    ret: SigRet::Value,
    effects: SigEffects::WRITES.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};

static UNREGISTER_SIG: NativeSig = NativeSig {
    entry: unregister_entry as *const (),
    thread: true,
    args: &[SigArg::Value, SigArg::Value],
    ret: SigRet::Value,
    effects: SigEffects::WRITES.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};

static REGISTRY_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: weak_new }),
    MethodDef::method("__init__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: registry_init }),
    MethodDef::method("register", NativeFn::Positional { min: 0, max: 3, f: registry_register }).with_sig(&REGISTER_SIG),
    MethodDef::method("unregister", NativeFn::JsOneArg(registry_unregister)).with_sig(&UNREGISTER_SIG),
];

/// Runs one registry's pending cleanups (a host job's function): no `NativeSig`, it calls
/// the registry's JS callback.
static CLEANUP_DEF: MethodDef = MethodDef::method("cleanupFinalizationRegistry", NativeFn::JsOneArg(cleanup));

/// `FinalizationRegistry(callback)` on an allocated instance (also `super(callback)`).
fn registry_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let callback = super::arg(args, 0);
    if !is_callable(rt, callback) {
        return Err(type_error(rt, "First argument to FinalizationRegistry should be a function"));
    }
    instance::set_field(rt, this, CALLBACK, callback);
    let ty = registered(rt, &CELLS_TYPE)?;
    let payload = native::alloc(rt, ty, Cells::default())?;
    instance::set_field(rt, this, STORAGE, payload);
    let list = registries(rt)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, list);
        let registries = native::get::<Registries>(&list).expect("registry list payload");
        registries.registries.borrow_mut().push(this);
        stored::<Registries>(rt, list);
        Ok(Value::NONE)
    })
}

/// The interpreter's registry list, created on first use.
fn registries(rt: &mut Rt) -> PyResult<Value> {
    let existing = state_rt(rt, &REGISTRIES);
    if !existing.is_unbound() {
        return Ok(existing);
    }
    let ty = registered(rt, &REGISTRIES_TYPE)?;
    let list = native::alloc(rt, ty, Registries::default())?;
    native::get::<Registries>(&list).expect("registry list payload").seen.set(CLEANUP_EPOCH.load(Ordering::Acquire));
    vm_of(rt).set_state(&REGISTRIES, list);
    Ok(list)
}

/// The [`Cells`] payload of the registry `this`.
fn cells_of(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if is_js_instance(rt, this, &JS_FINALIZATION_REGISTRY_TYPE) {
        let payload = instance::field(rt, this, STORAGE);
        if native::get::<Cells>(&payload).is_some() {
            return Ok(payload);
        }
    }
    Err(type_error(rt, "Called FinalizationRegistry function on a non-FinalizationRegistry object"))
}

fn registry_register(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (target, held, token) = (super::arg(args, 0), super::arg(args, 1), super::arg(args, 2));
    let payload = cells_of(rt, this)?;
    if !can_be_held_weakly(target) {
        return Err(type_error(rt, "register requires an object or a non-registered symbol as the target"));
    }
    if target == held {
        return Err(type_error(
            rt,
            "register expects the target object and the holdings parameter are not the same. Otherwise, the target can never be collected",
        ));
    }
    if !token.is_undefined() && !can_be_held_weakly(token) {
        return Err(type_error(rt, "register requires an object or a non-registered symbol as the unregistration token"));
    }
    let cells = native::get::<Cells>(&payload).expect("registry payload");
    cells.records.borrow_mut().push(Record { target, held, token });
    stored::<Cells>(rt, payload);
    Ok(Value::UNDEFINED)
}

fn registry_unregister(rt: &mut Rt, this: Value, token: Value) -> PyResult<Value> {
    let payload = cells_of(rt, this)?;
    if !can_be_held_weakly(token) {
        return Err(type_error(rt, "unregister requires an object or a non-registered symbol as the unregistration token"));
    }
    let cells = native::get::<Cells>(&payload).expect("registry payload");
    let mut records = cells.records.borrow_mut();
    let before = records.len();
    records.retain(|record| record.token != token);
    let removed = records.len() != before;
    drop(records);
    stored::<Cells>(rt, payload);
    Ok(Value::from_bool(removed))
}

extern "C" fn register_entry(th: *mut abi::Thread, this: Value, target: Value, held: Value, token: Value) -> Value {
    // SAFETY: compiled code calls typed entries with the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    registry_register(rt, this, &[target, held, token]).unwrap_or(Value::ERR)
}

extern "C" fn unregister_entry(th: *mut abi::Thread, this: Value, token: Value) -> Value {
    // SAFETY: compiled code calls typed entries with the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    registry_unregister(rt, this, token).unwrap_or(Value::ERR)
}

/// Calls the registry's callback with each pending held value, oldest first. An exception
/// is uncaught (the host reports it); the values not yet passed stay pending for the next
/// turn.
fn cleanup(rt: &mut Rt, _: Value, registry: Value) -> PyResult<Value> {
    let payload = cells_of(rt, registry)?;
    // The payload is not moved and stays alive with `registry`, which the job holds.
    let cells = native::get::<Cells>(&payload).expect("registry payload");
    let callback = instance::field(rt, registry, CALLBACK);
    loop {
        let held = {
            let mut pending = cells.pending.borrow_mut();
            if pending.is_empty() {
                break;
            }
            pending.remove(0)
        };
        let outcome = abi::rooted(rt, 2, |rt, roots| {
            roots.set(0, held);
            roots.set(1, callback);
            call_this(rt, callback, Value::UNDEFINED, &[held])
        });
        if let Err(raised) = outcome {
            if !cells.pending.borrow().is_empty() {
                CLEANUP_EPOCH.fetch_add(1, Ordering::Release);
            }
            return Err(raised);
        }
    }
    Ok(Value::UNDEFINED)
}

/// Queues a cleanup job for every registry of this interpreter that has pending held values,
/// when a collection since the last call left any. Called by the host's event loop between
/// jobs; cheap (one atomic load) when nothing was collected.
///
/// # Errors
/// Allocation failures.
pub(super) fn schedule_cleanups(vm: &mut VmThread) -> PyResult<()> {
    let state = vm.state(&REGISTRIES);
    let Some(registries) = native::get::<Registries>(&state) else { return Ok(()) };
    let epoch = CLEANUP_EPOCH.load(Ordering::Acquire);
    if registries.seen.get() == epoch {
        return Ok(());
    }
    registries.seen.set(epoch);
    let pending = |rt: &Rt, registry: &Value| {
        let payload = instance::field(rt, *registry, STORAGE);
        native::get::<Cells>(&payload).is_some_and(|cells| !cells.pending.borrow().is_empty())
    };
    let count = registries.registries.borrow().iter().filter(|registry| pending(&vm.rt, registry)).count();
    if count == 0 {
        return Ok(());
    }
    // The registries list holds them weakly: room for every due one is made before any is
    // copied out of it, and they are appended without allocating. One that a collection
    // here leaves pending too bumps the epoch and gets its job on the next call.
    let held = list::with_capacity(&mut vm.rt, count)?;
    let due: Vec<Value> = match native::get::<Registries>(&vm.state(&REGISTRIES)) {
        Some(registries) => registries
            .registries
            .borrow()
            .iter()
            .copied()
            .filter(|registry| pending(&vm.rt, registry))
            .take(count)
            .collect(),
        None => Vec::new(),
    };
    let rt = &mut vm.rt;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, held.value(rt));
        for registry in due {
            list::append(rt, held, registry)?;
        }
        let mut function = state_rt(rt, &CLEANUP_FUNCTION);
        if function.is_unbound() {
            function = descr::new_native_function(rt, &CLEANUP_DEF, Value::NONE)?;
            vm_of(rt).set_state(&CLEANUP_FUNCTION, function);
        }
        roots.set(1, function);
        for index in 0..list::len(held) {
            let registry = list::item_at(held, index).expect("a due registry");
            let args = tuple::from_slice(rt, &[registry])?;
            let u = Value::UNDEFINED;
            host::enqueue(vm_of(rt), Job { kind: JobKind::Callback, v: [roots[1], args, u, u] })?;
        }
        Ok(())
    })
}
