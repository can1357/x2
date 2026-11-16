//! Collector-specific operations, isolated from the public Python gc interface.

use core::ptr::NonNull;

use abi::{GcHeader, Value};
use objects::{PyResult, Rt};

pub(super) fn install(rt: &mut Rt, hook: fn(&mut vm::VmThread, &gc::HeapStats)) {
    // SAFETY: native module initialization uses the enclosing VmThread runtime.
    unsafe { vm::VmThread::from_rt(rt) }.set_collection_hook(Some(hook));
}

pub(super) const fn completion_batches(
    vm: &vm::VmThread,
    stats: &gc::HeapStats,
) -> [(i64, u64, u64); 2] {
    let baseline = vm.collection_baseline();
    [
        (
            0,
            stats
                .minor_collections
                .saturating_sub(baseline.minor_collections),
            stats
                .minor_objects_collected
                .saturating_sub(baseline.minor_objects_collected),
        ),
        (
            2,
            stats
                .major_collections
                .saturating_sub(baseline.major_collections),
            stats
                .major_objects_collected
                .saturating_sub(baseline.major_objects_collected),
        ),
    ]
}

pub(super) const fn suppress_notifications(rt: &mut Rt, suppressed: bool) {
    // SAFETY: native module functions use the enclosing VmThread runtime.
    unsafe { vm::VmThread::from_rt(rt) }.suppress_collection_notifications(suppressed);
}

pub(super) fn freeze(rt: &mut Rt) {
    rt.heap_mut().freeze();
}

pub(super) fn unfreeze(rt: &mut Rt) {
    rt.heap_mut().unfreeze();
}

pub(super) const fn freeze_count(rt: &Rt) -> usize {
    rt.heap().frozen_objects()
}

pub(super) fn is_frozen(rt: &Rt, value: Value) -> bool {
    objects::object_of(value).is_some_and(|object| rt.heap().is_frozen(object))
}

pub(super) const fn enabled(rt: &Rt) -> bool {
    rt.heap().automatic_collection()
}

pub(super) const fn set_enabled(rt: &mut Rt, enabled: bool) {
    rt.heap_mut().set_automatic_collection(enabled);
}

pub(super) fn collect(rt: &mut Rt, generation: i64) -> PyResult<usize> {
    let before = rt.heap().stats().objects_collected;
    if generation == 0 {
        rt.heap_mut().collect_young();
    } else {
        // SAFETY: this runtime is the first field of its enclosing VmThread.
        let floor = unsafe { vm::VmThread::from_rt(rt) }.driver_native_sp();
        // The caller has registered every needed native-local Value as an
        // explicit root before excluding frames below the active driver.
        rt.heap_mut().collect_with_native_floor(floor);
    }
    let collected = rt.heap().stats().objects_collected - before;
    // SAFETY: the runtime belongs to its enclosing VmThread. The service invokes
    // weak callbacks before finalizers and reports their errors as unraisable.
    unsafe { vm::VmThread::from_rt(rt) }.service_collector_queues()?;
    Ok(collected as usize)
}

pub(super) const fn set_thresholds(rt: &mut Rt, nursery: usize, old_scan: u32) {
    rt.heap_mut().set_allocation_threshold(nursery);
    rt.heap_mut()
        .set_major_growth_percent(old_scan.saturating_mul(5));
}

pub(super) const fn count(rt: &Rt) -> (usize, u64) {
    (
        rt.heap().allocations_since_collection(),
        rt.heap().stats().minor_collections_since_major,
    )
}

pub(super) const fn stats(rt: &Rt) -> [(u64, u64); 3] {
    let stats = rt.heap().stats();
    [
        (stats.minor_collections, stats.minor_objects_collected),
        (0, 0),
        (stats.major_collections, stats.major_objects_collected),
    ]
}

pub(super) fn is_old(value: Value) -> bool {
    has_flag(value, abi::GcFlags::OLD)
}

pub(super) fn is_finalized(value: Value) -> bool {
    has_flag(value, abi::GcFlags::FINALIZED)
}

fn has_flag(value: Value, flag: abi::GcFlags) -> bool {
    objects::object_of(value).is_some_and(|object| {
        // SAFETY: the argument is a live heap value, and no allocation occurs
        // while reading its stable, non-moving header.
        unsafe { object.as_ref() }.flags().contains(flag)
    })
}

/// Whether `object` is a Python object: internal storage (`ObjKind::Buffer` holding list
/// items, dict tables and builders) has no type and is never a Python value.
const fn is_python_object(object: NonNull<GcHeader>) -> bool {
    // SAFETY: heap visitors yield allocated objects, whose headers are initialised.
    !unsafe { object.as_ref() }.ty().is_null()
}

pub(super) fn objects(rt: &Rt, mut visitor: impl FnMut(Value)) {
    rt.heap().visit_objects(|object| {
        if is_python_object(object) {
            // SAFETY: the heap visitor yields allocated objects without running Python.
            visitor(unsafe { rt.box_object(object) });
        }
    });
}

pub(super) fn referents(rt: &Rt, value: Value, mut visitor: impl FnMut(Value)) {
    let Some(object) = objects::object_of(value) else {
        return;
    };
    let direct = if let Some(list) = objects::Gc::<objects::list::List>::downcast(value) {
        for index in (0..objects::list::len(list)).rev() {
            visitor(objects::list::item_at(list, index).expect("list index"));
        }
        true
    } else if let Some(tuple) = objects::Gc::<objects::tuple::Tuple>::downcast(value) {
        for index in (0..objects::tuple::len(tuple)).rev() {
            visitor(objects::tuple::item(tuple, index));
        }
        true
    } else if let Some(dict) = objects::Gc::<objects::dict::Dict>::downcast(value) {
        let mut cursor = 0;
        while let Some((key, value)) = objects::dict::next_item(dict, &mut cursor) {
            visitor(value);
            if !rt.is_exact(key, objects::BuiltinType::Str) {
                visitor(key);
            }
        }
        true
    } else {
        objects::family_of(value) == Some(abi::ObjKind::Instance)
    };
    if direct {
        if let Some(fields) = rt.fields(value) {
            for index in 0..fields.len() {
                let value = fields.get(index);
                if !value.is_unbound() {
                    visitor(value);
                }
            }
        }
    } else {
        // An owner's storage buffer is not a referent CPython would show; the owner's trace
        // function reports the values kept in it directly.
        rt.heap().visit_referents(object, |referent| {
            if is_python_object(referent) {
                // SAFETY: kind tracing yields live object headers; no collection occurs.
                visitor(unsafe { rt.box_object(referent) });
            }
        });
    }
    if rt.type_of(value).has_flags(objects::TypeFlags::HEAP_TYPE) {
        visitor(rt.type_of(value).value(rt));
    }
}
