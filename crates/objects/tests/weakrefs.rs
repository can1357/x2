//! Weak references: registration, the canonical lookups, clearing by the collector, the
//! callback queue, lookup cost with 100k references, and the sweep cost of minor and major
//! collections. Run once normally and once with
//! `X2_GC_STRESS=1`.

mod support;

use std::cell::RefCell;

use abi::{Thread, Value};
use objects::layout::Gc;
use objects::typeops::{self, StaticTypeSpec};
use objects::weakref::{self, WeakKind, WeakRef};
use objects::{BuiltinType, PyResult, Rt, Type, TypeFlags, instance, list, set};
use support::{Runtime, collect, describe_pending, scrub_stack, stress_mode};

thread_local! {
    /// `(reference bits, callback int)` per callback the recording hook ran, in order.
    static CALLED: RefCell<Vec<(u64, i64)>> = const { RefCell::new(Vec::new()) };
    /// `(exception type, message)` per unraisable report, in order.
    static UNRAISABLE: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

/// Records unraisable reports.
fn record_unraisable(rt: &mut Rt, exception: Value, object: Value, message: &str) {
    assert!(object.is_none(), "weak callbacks report no object");
    let name = rt.type_name(exception).to_string();
    UNRAISABLE.with(|reports| reports.borrow_mut().push((name, message.to_owned())));
}

/// The callback hook of these tests: records instead of calling. Callbacks are small ints.
fn record(_rt: &mut Rt, reference: Value, callback: Value) {
    CALLED.with(|called| {
        called
            .borrow_mut()
            .push((reference.to_bits(), callback.as_int()));
    });
}

/// The recorded callbacks, emptied.
fn take_called() -> Vec<(u64, i64)> {
    CALLED.with(|called| called.take())
}

/// An immediate int.
const fn int(value: i64) -> Value {
    Value::int(value).expect("small test int")
}

/// A stand-in for `_weakref.ref`: a static type with the weak-reference layout.
fn ref_type(rt: &mut Rt) -> Gc<Type> {
    let spec = StaticTypeSpec {
        name: "ref",
        module: "_weakref",
        doc: None,
        layout: weakref::layout(),
        flags: TypeFlags::BASE_TYPE,
        methods: &[],
    };
    let ty = typeops::new_static_type(rt, &spec, &[]);
    ok(rt, ty, "new_static_type")
}

/// A new empty set: a referent that supports weak references.
fn referent(rt: &mut Rt) -> Value {
    let target = set::new(rt);
    ok(rt, target, "set::new")
}

/// Unwraps `result`, panicking with the pending exception's class and message.
#[track_caller]
fn ok<T>(rt: &Rt, result: PyResult<T>, what: &str) -> T {
    result.unwrap_or_else(|_| panic!("{what}: {}", describe_pending(rt)))
}

/// Allocates a weak reference with `callback` (`NONE` for none).
fn reference(
    rt: &mut Rt,
    ty: Gc<Type>,
    target: Value,
    callback: Value,
    kind: WeakKind,
) -> Gc<WeakRef> {
    let result = weakref::allocate(rt, ty, target, callback, kind);
    ok(rt, result, "weakref::allocate")
}

/// Builds a referent with a basic ref and two references with callbacks 1 and 2, and returns
/// the references only, so the referent is unreachable once this frame is gone.
#[inline(never)]
fn doomed_referent(rt: &mut Rt, ty: Gc<Type>) -> [Gc<WeakRef>; 3] {
    let target = referent(rt);
    let basic = reference(rt, ty, target, Value::NONE, WeakKind::BasicRef);
    let first = reference(rt, ty, target, int(1), WeakKind::Other);
    let second = reference(rt, ty, target, int(2), WeakKind::Other);
    [basic, first, second]
}

/// Registers a reference with callback 9 to `target` and drops it.
#[inline(never)]
fn doomed_reference(rt: &mut Rt, ty: Gc<Type>, target: Value) {
    reference(rt, ty, target, int(9), WeakKind::Other);
}

#[test]
fn registration_and_canonical_lookups() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let ty = ref_type(rt);
    let target = referent(rt);
    assert_eq!(weakref::count(rt, target), 0);
    assert!(weakref::head(rt, target).is_none());

    let older = reference(rt, ty, target, int(1), WeakKind::Other);
    let basic = reference(rt, ty, target, Value::NONE, WeakKind::BasicRef);
    let proxy = reference(rt, ty, target, Value::NONE, WeakKind::BasicProxy);
    let newer = reference(rt, ty, target, int(2), WeakKind::Other);

    assert_eq!(basic.target(), Some(target));
    assert_eq!(basic.callback(), None);
    assert_eq!(newer.callback(), Some(int(2)));
    assert_eq!(basic.hash.get(), -1);
    assert_eq!(weakref::basic(rt, target, WeakKind::BasicRef), Some(basic));
    assert_eq!(
        weakref::basic(rt, target, WeakKind::BasicProxy),
        Some(proxy)
    );
    assert_eq!(weakref::count(rt, target), 4);
    assert_eq!(weakref::head(rt, target), Some(basic));

    // CPython's order: basic ref, basic proxy, then the others newest first.
    let refs = weakref::list(rt, target).expect("getweakrefs");
    let refs = Gc::<list::List>::downcast(refs).expect("a list");
    let order: Vec<Value> = (0..list::len(refs))
        .filter_map(|i| list::item_at(refs, i))
        .collect();
    let expected = [basic, proxy, newer, older].map(|reference| reference.value(rt));
    assert_eq!(order, expected);
    assert_eq!(weakref::stats(rt).references, 4);
}

#[test]
fn eligibility_follows_the_type_flag() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let ty = ref_type(rt);
    let target = referent(rt);
    assert!(weakref::supports(rt, target));
    assert!(
        weakref::supports(rt, rt.ty(BuiltinType::Int).value(rt)),
        "types support it"
    );
    assert!(!weakref::supports(rt, int(3)));
    let empty = list::from_slice(rt, &[]).expect("list");
    assert!(!weakref::supports(rt, empty));

    let result = weakref::allocate(rt, ty, int(3), Value::NONE, WeakKind::BasicRef);
    assert!(result.is_err());
    assert_eq!(
        describe_pending(rt),
        "TypeError: cannot create weak reference to 'int' object"
    );
    rt.clear_exception();

    // A native static type opts in with the flag; without it, its instances do not qualify.
    for (flags, supported) in [
        (TypeFlags::SUPPORTS_WEAKREF, true),
        (TypeFlags::NONE, false),
    ] {
        let spec = StaticTypeSpec {
            name: "native",
            module: "test",
            doc: None,
            layout: instance::layout(0),
            flags,
            methods: &[],
        };
        // A static type without its own `__new__` cannot be called (CPython's
        // DISALLOW_INSTANTIATION), so the instance is allocated directly.
        let native = typeops::new_static_type(rt, &spec, &[]);
        let native = ok(rt, native, "new_static_type");
        let object = instance::new(rt, native);
        let object = ok(rt, object, "instance::new");
        assert_eq!(weakref::supports(rt, object), supported);
    }
}

#[test]
fn collection_clears_references_and_queues_callbacks_newest_first() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    rt.set_weakref_callback(record);
    take_called();
    let ty = ref_type(rt);
    let [basic, first, second] = doomed_referent(rt, ty);
    rt.th.clear_poll(Thread::POLL_WEAKREF);
    collect(rt);

    for reference in [basic, first, second] {
        assert_eq!(reference.target(), None, "cleared");
        assert_eq!(
            reference.callback(),
            None,
            "the callback moved to the queue"
        );
    }
    let stats = weakref::stats(rt);
    assert_eq!((stats.referents, stats.references, stats.queued), (0, 0, 2));
    assert_ne!(
        rt.th.pending_poll() & Thread::POLL_WEAKREF,
        0,
        "the poll bit is raised"
    );

    // Queued references and callbacks are roots until serviced.
    collect(rt);
    assert_eq!(weakref::stats(rt).queued, 2);

    rt.service_weakref_callbacks();
    let expected = [
        (second.value(rt).to_bits(), 2),
        (first.value(rt).to_bits(), 1),
    ];
    assert_eq!(take_called(), expected);
    assert_eq!(rt.th.pending_poll() & Thread::POLL_WEAKREF, 0);
    assert_eq!(weakref::stats(rt).queued, 0);
}

#[test]
fn unreachable_references_never_call_back() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    rt.set_weakref_callback(record);
    take_called();
    let ty = ref_type(rt);
    abi::rooted(rt, 1, |rt, slots| {
        slots.set(0, referent(rt));
        doomed_reference(rt, ty, slots[0]);
        collect(rt);
        let stats = weakref::stats(rt);
        assert_eq!((stats.referents, stats.references, stats.queued), (0, 0, 0));
        slots.set(0, Value::NONE);
        collect(rt);
    });
    rt.service_weakref_callbacks();
    assert!(take_called().is_empty());
}

#[test]
fn lookups_do_not_scale_with_the_number_of_references() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let count = if stress_mode() { 300 } else { 100_000 };
    let ty = ref_type(rt);
    abi::rooted(rt, 2 * count, |rt, slots| {
        let (mut targets, mut references) = slots.split_at_mut(count);
        register_many(rt, ty, &mut targets, &mut references);
        assert_eq!(weakref::stats(rt).references, count);
        let before = weakref::stats(rt).probes;
        check_many(rt, &targets, &references);
        let probes = weakref::stats(rt).probes - before;
        assert!(
            probes <= 2 * count as u64,
            "{probes} probes for {count} referents"
        );

        targets.fill(Value::NONE);
        collect(rt);
        let stats = weakref::stats(rt);
        assert_eq!((stats.referents, stats.references), (0, 0));
        assert!(all_cleared(&references));
    });
}

/// Fills `targets` with new referents and `references` with a basic ref to each.
#[inline(never)]
fn register_many(
    rt: &mut Rt,
    ty: Gc<Type>,
    targets: &mut abi::RootSlots<'_>,
    references: &mut abi::RootSlots<'_>,
) {
    for (target, slot) in targets.cells().iter().zip(references.cells()) {
        let value = referent(rt);
        target.set(value);
        slot.set(reference(rt, ty, value, Value::NONE, WeakKind::BasicRef).value(rt));
    }
}

/// Checks every per-referent lookup of [`register_many`]'s pairs.
#[inline(never)]
fn check_many(rt: &Rt, targets: &[Value], references: &[Value]) {
    for (&target, &slot) in targets.iter().zip(references) {
        let expected = Gc::<WeakRef>::downcast(slot).expect("a weak reference");
        assert_eq!(
            weakref::basic(rt, target, WeakKind::BasicRef),
            Some(expected)
        );
        assert_eq!(weakref::head(rt, target), Some(expected));
        assert_eq!(weakref::count(rt, target), 1);
        assert_eq!(expected.target(), Some(target));
    }
}

/// True when every reference in `references` was cleared.
#[inline(never)]
fn all_cleared(references: &[Value]) -> bool {
    references.iter().all(|&slot| {
        Gc::<WeakRef>::downcast(slot).is_some_and(|reference| reference.target().is_none())
    })
}

#[test]
fn callbacks_run_through_call_without_a_hook() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let ty = ref_type(rt);
    rt.set_unraisable_hook(record_unraisable);
    UNRAISABLE.with(|reports| reports.borrow_mut().clear());
    // Without a callback hook the runtime calls `callback(reference)`; an int callback raises
    // TypeError, which is reported as unraisable and does not stay pending.
    let [_, first, _] = doomed_referent(rt, ty);
    collect(rt);
    assert_eq!(weakref::stats(rt).queued, 2);
    rt.service_weakref_callbacks();
    assert!(!rt.is_pending());
    let reports = UNRAISABLE.with(|reports| reports.take());
    let expected = [2, 1].map(|callback| {
        let message = format!("Exception ignored while calling weakref callback {callback}");
        (String::from("TypeError"), message)
    });
    assert_eq!(reports, expected);
    assert_eq!(first.target(), None);
    assert_eq!(weakref::stats(rt).queued, 0);
}

/// A minor collection after clearing the dead native stack.
#[inline(never)]
fn collect_young(rt: &mut Rt) {
    scrub_stack();
    rt.heap_mut().collect_young();
}

#[test]
fn minor_sweeps_visit_only_entries_touched_since_the_last_collection() {
    // Under stress every allocation collects, so no entry stays young long enough to count.
    if stress_mode() {
        return;
    }
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let ty = ref_type(rt);
    let count = 200;
    abi::rooted(rt, 2 * count + 2, |rt, slots| {
        let (mut old, mut young) = slots.split_at_mut(2 * count);
        let (mut targets, mut references) = old.split_at_mut(count);
        register_many(rt, ty, &mut targets, &mut references);
        collect(rt);
        assert_eq!(weakref::stats(rt).referents, count);

        // One referent registered after the major: a minor visits its entry only.
        young.set(0, referent(rt));
        young.set(
            1,
            reference(rt, ty, young[0], Value::NONE, WeakKind::BasicRef).value(rt),
        );
        let before = weakref::stats(rt).swept;
        collect_young(rt);
        assert_eq!(weakref::stats(rt).swept - before, 1);

        // Nothing was touched since that minor: the next minor visits nothing.
        let before = weakref::stats(rt).swept;
        collect_young(rt);
        assert_eq!(weakref::stats(rt).swept - before, 0);

        // A major visits every entry.
        let before = weakref::stats(rt).swept;
        collect(rt);
        assert_eq!(weakref::stats(rt).swept - before, count as u64 + 1);
    });
}

#[test]
fn an_old_dead_referent_is_cleared_by_the_next_major_not_by_a_minor() {
    if stress_mode() {
        return;
    }
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let ty = ref_type(rt);
    abi::rooted(rt, 2, |rt, slots| {
        // The referent is only ever handled in returned helper frames, which `scrub_stack`
        // clears: a copy in this live frame would be a conservative root.
        old_doomed_target(rt, ty, slots);
        scrub_stack();
        collect_young(rt);
        assert!(has_target(slots[1]), "old objects survive a minor");
        scrub_stack();
        collect(rt);
        // A marking cycle already running when the referent was dropped keeps it as floating
        // garbage until it ends; the second full collection is a fresh cycle.
        collect(rt);
        assert!(!has_target(slots[1]), "a full collection clears it");
    });
}

/// Makes `slots[1]` a weak reference to a referent that is old and, on return, unreachable:
/// the referent stays rooted in `slots[0]` across a full collection, then is dropped.
#[inline(never)]
fn old_doomed_target(rt: &mut Rt, ty: Gc<Type>, slots: &mut abi::RootSlots<'_>) {
    slots.set(0, referent(rt));
    slots.set(
        1,
        reference(rt, ty, slots[0], Value::NONE, WeakKind::BasicRef).value(rt),
    );
    collect(rt);
    slots.set(0, Value::NONE);
}

/// Whether the weak reference `weak` still has a target. Reads it in its own frame, so the
/// referent's address does not linger in the caller's.
#[inline(never)]
fn has_target(weak: Value) -> bool {
    Gc::<WeakRef>::downcast(weak)
        .expect("the weak reference")
        .target()
        .is_some()
}

#[test]
fn a_young_dead_referent_is_cleared_by_a_minor() {
    if stress_mode() {
        return;
    }
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let ty = ref_type(rt);
    collect(rt);
    abi::rooted(rt, 1, |rt, slots| {
        doomed_target(rt, ty, &slots.cells()[0]);
        scrub_stack();
        collect_young(rt);
        let weak = Gc::<WeakRef>::downcast(slots[0]).expect("the weak reference");
        assert_eq!(weak.target(), None);
        assert_eq!(weakref::stats(rt).referents, 0);
    });
}

/// Stores into `slot` a weak reference to a young referent nothing else holds.
#[inline(never)]
fn doomed_target(rt: &mut Rt, ty: Gc<Type>, slot: &core::cell::Cell<Value>) {
    let target = referent(rt);
    slot.set(reference(rt, ty, target, Value::NONE, WeakKind::BasicRef).value(rt));
}
