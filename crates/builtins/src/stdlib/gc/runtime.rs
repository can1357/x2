//! Collector-specific operations, isolated from the public Python gc interface.

use core::ptr::NonNull;

use abi::{GcHeader, RootRange, Value};
use objects::list::{self, List};
use objects::{Gc, PyResult, Rt};

pub(super) fn install(rt: &mut Rt, hook: fn(&mut vm::VmThread, &gc::HeapStats)) {
    // SAFETY: native module initialization uses the enclosing VmThread runtime.
    unsafe { vm::VmThread::from_rt(rt) }.set_collection_hook(Some(hook));
}

/// One generation's collector counters, as `gc.get_stats()` and the callbacks report them.
#[derive(Clone, Copy)]
pub(super) struct Counters {
    /// Collections completed.
    pub collections: u64,
    /// Objects freed.
    pub collected: u64,
    /// Objects examined (`candidates`).
    pub candidates: u64,
    /// Seconds spent collecting (`duration`).
    pub duration: f64,
}

impl Counters {
    /// No collection: the `start` phase and the unused middle generation.
    pub(super) const EMPTY: Self = Self {
        collections: 0,
        collected: 0,
        candidates: 0,
        duration: 0.0,
    };

    const fn minor(stats: &gc::HeapStats) -> Self {
        Self {
            collections: stats.minor_collections,
            collected: stats.minor_objects_collected,
            candidates: stats.minor_candidates,
            duration: stats.minor_time.as_secs_f64(),
        }
    }

    const fn major(stats: &gc::HeapStats) -> Self {
        Self {
            collections: stats.major_collections,
            collected: stats.major_objects_collected,
            candidates: stats.major_candidates,
            duration: stats.major_time.as_secs_f64(),
        }
    }

    /// The counters accumulated since `earlier`.
    const fn since(self, earlier: Self) -> Self {
        Self {
            collections: self.collections.saturating_sub(earlier.collections),
            collected: self.collected.saturating_sub(earlier.collected),
            candidates: self.candidates.saturating_sub(earlier.candidates),
            duration: (self.duration - earlier.duration).max(0.0),
        }
    }

    /// The sum of two generations' counters.
    const fn plus(self, other: Self) -> Self {
        Self {
            collections: self.collections + other.collections,
            collected: self.collected + other.collected,
            candidates: self.candidates + other.candidates,
            duration: self.duration + other.duration,
        }
    }
}

/// The automatic collections since the last notification, as (generation, counters) batches:
/// minors as generation 0, majors as generation 2.
pub(super) const fn completion_batches(
    vm: &vm::VmThread,
    stats: &gc::HeapStats,
) -> [(i64, Counters); 2] {
    let baseline = vm.collection_baseline();
    [
        (0, Counters::minor(stats).since(Counters::minor(baseline))),
        (2, Counters::major(stats).since(Counters::major(baseline))),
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

pub(super) fn set_enabled(rt: &mut Rt, enabled: bool) {
    rt.heap_mut().set_automatic_collection(enabled);
}

/// The most full collections one explicit `gc.collect()` runs to reach its fixpoint.
const MAX_PASSES: usize = 16;

/// Collects `generation` and returns what that collection did (`collections` is unused).
///
/// A full collection (generations 1 and 2) runs to a fixpoint, so that one `gc.collect()`
/// frees what CPython's reference counting plus one cycle collection would have: it
/// collects and runs the finalizers and the C API's releases, and collects again while a
/// pass resurrected objects for finalization or released C objects (whose deallocation may
/// drop the last reference to further objects), at most [`MAX_PASSES`] times. `collected`
/// is then CPython's count, the cyclic garbage the passes found, which is 0 for a program
/// without reference cycles.
///
/// With `garbage` (`DEBUG_SAVEALL`), a full collection keeps the cyclic garbage it counts and
/// appends it to that list (`gc.garbage`) instead of freeing it; `report` (`DEBUG_COLLECTABLE`)
/// then also prints CPython's `gc: collectable <type address>` line for each saved object.
pub(super) fn collect(
    rt: &mut Rt,
    generation: i64,
    garbage: Option<Gc<List>>,
    report: bool,
) -> PyResult<Counters> {
    let before = both(&rt.heap().stats());
    if generation == 0 {
        rt.heap_mut().collect_young();
        let done = both(&rt.heap().stats()).since(before);
        service(rt)?;
        return Ok(done);
    }
    let mut cyclic = 0;
    rt.heap_mut().set_save_cyclic_garbage(garbage.is_some());
    // The collection log (`_remote_debugging.get_gc_stats`) files these majors under the
    // generation asked for, as CPython does.
    rt.heap_mut()
        .set_major_generation(if generation == 1 { 1 } else { 2 });
    let passes = collect_passes(rt, &mut cyclic);
    rt.heap_mut().set_major_generation(2);
    rt.heap_mut().set_save_cyclic_garbage(false);
    let saved = save(rt, garbage, report);
    passes?;
    saved?;
    let mut done = both(&rt.heap().stats()).since(before);
    done.collected = cyclic as u64;
    Ok(done)
}

/// The passes of a full collection's fixpoint, adding each pass's census to `cyclic`.
fn collect_passes(rt: &mut Rt, cyclic: &mut usize) -> PyResult<()> {
    // Counts left by automatic collections are not this collection's.
    rt.take_capi_cyclic();
    for _ in 0..MAX_PASSES {
        let queued = rt.heap().stats().finalizers_queued;
        let releases = rt.capi_releases();
        // SAFETY: this runtime is the first field of its enclosing VmThread.
        let floor = unsafe { vm::VmThread::from_rt(rt) }.untraced_driver_native_sp();
        // The caller has registered every needed native-local Value as an
        // explicit root before excluding frames below the active driver.
        *cyclic += rt.heap_mut().collect_with_native_floor(floor);
        service(rt)?;
        *cyclic += rt.take_capi_cyclic();
        if rt.heap().stats().finalizers_queued == queued && rt.capi_releases() == releases {
            break;
        }
    }
    Ok(())
}

/// Appends the cyclic garbage the heap saved to `garbage` (in the order the heap found it)
/// and, with `report`, prints `gc: collectable <type address>` for each, as CPython's
/// `DEBUG_COLLECTABLE` does. Without a list nothing was saved.
fn save(rt: &mut Rt, garbage: Option<Gc<List>>, report: bool) -> PyResult<()> {
    let Some(garbage) = garbage else {
        return Ok(());
    };
    let saved: Vec<Value> = rt
        .heap_mut()
        .take_saved_garbage()
        .into_iter()
        // SAFETY: the heap kept each saved object alive until this hand-over.
        .map(|object| unsafe { rt.box_object(object) })
        .collect();
    #[cfg(not(target_os = "emscripten"))]
    let saved = {
        // The C-only members of the garbage, rooted by the C API until this hand-over.
        let mut saved = saved;
        saved.extend(capi::take_saved_garbage(rt));
        saved
    };
    // The heap no longer roots them: root the copies while the list grows (G1).
    let mut roots = RootRange::new(saved.as_ptr(), saved.len());
    // SAFETY: `roots` stays on this frame until unlinked, and `saved` is not resized.
    unsafe { rt.thread_mut().link_roots(&raw mut roots) };
    let result = saved.iter().try_for_each(|&value| {
        if report {
            eprintln!(
                "gc: collectable <{} {:p}>",
                rt.type_name(value),
                value.as_ptr::<u8>()
            );
        }
        list::append(rt, garbage, value)
    });
    // SAFETY: linked above.
    unsafe { rt.thread_mut().unlink_roots(&raw mut roots) };
    result
}

/// Runs the weak callbacks, the finalizers and the C API's releases a collection queued.
fn service(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: the runtime belongs to its enclosing VmThread. The service invokes
    // weak callbacks before finalizers and reports their errors as unraisable.
    unsafe { vm::VmThread::from_rt(rt) }.service_collector_queues()
}

/// Minor and major counters together: a young collection may finish a major cycle.
const fn both(stats: &gc::HeapStats) -> Counters {
    Counters::minor(stats).plus(Counters::major(stats))
}

/// Applies explicitly requested Python thresholds without tightening the default byte budget.
pub(super) fn set_thresholds(rt: &mut Rt, nursery: i32, old_scan: u32) {
    let object_limit = match nursery {
        ..0 => 1,
        super::DEFAULT_THRESHOLD0.. => usize::MAX,
        n => n as usize,
    };
    let heap = rt.heap_mut();
    heap.set_allocation_threshold(object_limit);
    heap.set_major_growth_percent(old_scan.saturating_mul(5));
}

pub(super) fn count(rt: &Rt) -> (usize, u64) {
    (
        rt.heap().allocations_since_collection(),
        rt.heap().minor_collections_since_major(),
    )
}

/// `gc.get_stats()`: minors at index zero, majors at index two, the middle entry empty.
pub(super) fn stats(rt: &Rt) -> [Counters; 3] {
    let stats = rt.heap().stats();
    [
        Counters::minor(&stats),
        Counters::EMPTY,
        Counters::major(&stats),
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
    // The runtime's private markers (an unset slot, a missing entry, a cleared cell) are no
    // Python objects: handing one out would let it into containers whose iteration it ends.
    let mut visitor = |referent: Value| {
        let private = [
            Value::UNBOUND,
            Value::NO_SELF,
            Value::MISSING,
            Value::ERR,
            Value::CLEARED,
        ];
        if !private.contains(&referent) {
            visitor(referent);
        }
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
        // function reports the values kept in it directly. Neither is a private table (a
        // function's out-of-line members): its values are the owner's.
        rt.heap().visit_referents(object, |referent| {
            if is_python_object(referent) {
                // SAFETY: kind tracing yields live object headers; no collection occurs.
                let referent = unsafe { rt.box_object(referent) };
                match objects::Gc::<objects::tuple::Tuple>::exact(referent).filter(|&table| objects::tuple::is_private_table(table)) {
                    Some(table) => {
                        for index in 0..objects::tuple::len(table) {
                            visitor(objects::tuple::item(table, index));
                        }
                    }
                    None => visitor(referent),
                }
            }
        });
    }
    if rt.type_of(value).has_flags(objects::TypeFlags::HEAP_TYPE) {
        visitor(rt.type_of(value).value(rt));
    }
}
