//! The collector hooks of the C API (`docs/contracts/capi.md` §10): C-held references as
//! roots, the weak sweep of the bindings, and the safe-point service that releases C objects
//! whose x2 objects died.

use core::ptr::NonNull;

use abi::{GcFlags, GcHeader, Thread, Value};
use gc::{CollectionKind, Liveness, Roots};
use objects::{CObject, CapiHooks, Gc, Rt, Slot, TypeFlags};

use crate::ffi::{Py_TPFLAGS_HAVE_GC, PyObject};
use crate::mirror::{self, MirrorFlags};
use crate::{CapiState, pins, refcnt};

/// The record registered with the runtime by [`crate::init`].
pub static HOOKS: CapiHooks = CapiHooks {
    c_refcount,
    report_roots,
    sweep_weak,
    service,
    finalize,
    c_dict_get: crate::types::c_dict_get,
    c_dict_make: crate::types::c_dict_make,
    set_c_dict: crate::types::set_c_dict,
    new_c_long: crate::long::new_c_long,
};

/// Looks up a mortal mirror without making a C reference just to count references.
fn c_refcount(value: Value) -> u32 {
    // SAFETY: the runtime invokes this hook after C API initialization, with the GIL.
    unsafe {
        let Some(op) = mirror::lookup(value).filter(|&op| !refcnt::is_immortal(op)) else {
            return 0;
        };
        let count = mirror::c_count(op);
        if count == 0 {
            return 0;
        }
        pins::subtract_refs(&crate::state().pin_tables, op, count)
    }
}

/// Reports the x2 value of every bound C object C references (`ob_refcnt > 0`) whose value
/// this collection could free, and the strong roots (`docs/contracts/capi.md` §10.3).
///
/// `Py_INCREF` is inline in the headers, so a released pointer can become C-held without x2
/// seeing it; completeness therefore comes from scanning counts, not from a list maintained on
/// increments. A minor collection can free only young x2 objects, and every binding to a
/// young object is on `CapiState::young` (made since the previous collection, or kept there
/// by its weak sweep because the object stayed young, see [`sweep_weak`]); the verifier
/// scans every binding. A major collection roots only the C objects referenced from outside
/// the C objects it can traverse (trial deletion, [`crate::cycles::report_major`]), so cycles
/// through C objects are collected.
unsafe fn report_roots(state: *mut (), roots: &mut Roots<'_>) {
    // SAFETY: `state` is the CapiState registered with these hooks; nothing else uses it
    // during a collection.
    let state = unsafe { &mut *state.cast::<CapiState>() };
    match roots.kind() {
        CollectionKind::Minor => {
            for &op in &state.young {
                // SAFETY: listed objects are bound, hence valid.
                unsafe { report_held(roots, op.as_ptr()) };
            }
        }
        CollectionKind::Major if roots.is_verify() => {
            let bound = state.bindings.values().chain(&state.natives);
            // Young extension blocks are not in `bindings`; young mirrors are reported twice.
            for &op in bound.chain(&state.young) {
                // SAFETY: as above.
                unsafe { report_held(roots, op.as_ptr()) };
            }
        }
        // SAFETY: the root report of a major collection.
        CollectionKind::Major => unsafe { crate::cycles::report_major(state, roots) },
    }
    roots.values(&state.roots);
    state.held_views.report(roots);
    roots.values(&state.saved_garbage);
}

/// Reports the value of the bound C object `op` when C references it.
#[inline]
unsafe fn report_held(roots: &mut Roots<'_>, op: *mut PyObject) {
    // SAFETY: a valid bound object (caller contract); statics have no head.
    unsafe {
        let count = refcnt::count(op);
        if count == 0 || !mirror::has_head(op) {
            return;
        }
        let head = mirror::head(op);
        if (*head).flags & MirrorFlags::X2_REF == 0 || count > 1 {
            roots.value((*head).value);
        }
    }
}

/// Drops the bindings of objects that died: their C objects become orphans, and those no
/// C code references are queued for release. An extension block whose companion died is queued
/// for its `tp_dealloc` the same way. Runs after finalizer resurrection, so a dead object is
/// freed by this collection (a companion with a pending finalizer survived it).
///
/// A minor collection only visits `CapiState::young` (old objects are live in a minor); a
/// survivor that stays young, reached only from a dead object with a finalizer, keeps its
/// binding there, so the next minor still roots it while C holds it and drops the binding when
/// it dies. A major one visits every binding. In a major collection a dead object that C
/// still references was referenced only by other unreachable C objects (trial deletion rooted
/// every other one): it is cyclic garbage, held for [`crate::cycles::clear_garbage`] with the
/// tracked C-only blocks the marking never reached.
unsafe fn sweep_weak(state: *mut (), liveness: &Liveness<'_>, th: &Thread) {
    // SAFETY: `state` is the CapiState registered with these hooks; nothing else uses it
    // during a collection.
    let state = unsafe { &mut *state.cast::<CapiState>() };
    state.epoch = state.epoch.wrapping_add(1);
    let mut queued = false;
    match liveness.kind() {
        CollectionKind::Minor => {
            // Compacted in place: entries whose objects stay young keep their order and get
            // their new index as `link`; the rest are unlisted.
            let mut young = core::mem::take(&mut state.young);
            let mut kept = 0_usize;
            young.retain(|&op| {
                let op = op.as_ptr();
                // SAFETY: listed objects are bound headed objects; the entry is unlisted here
                // unless it is kept below.
                let (head, value) = unsafe {
                    let head = mirror::head(op);
                    (*head).link = u32::MAX;
                    (head, (*head).value)
                };
                let address = value.addr();
                let Some(object) = NonNull::new(address as *mut GcHeader) else {
                    return false;
                };
                let native = Gc::<CObject>::downcast(value).is_some();
                if liveness.is_object_live(object) {
                    // SAFETY: a live object is allocated; its header is initialised. Marking
                    // made every survivor old except those the finalizer rescue reached only.
                    let stays_young = !unsafe { object.as_ref() }.flags().contains(GcFlags::OLD);
                    if stays_young {
                        // SAFETY: as above.
                        unsafe { (*head).link = u32::try_from(kept).unwrap_or(u32::MAX) };
                        kept += 1;
                        return true;
                    }
                    if native {
                        // SAFETY: as above.
                        unsafe { mirror::list_push(&mut state.natives, op) };
                    }
                    return false;
                }
                // SAFETY: a bound object of a dead x2 object.
                if let Some(released) = unsafe { orphan(op, state, false) } {
                    if !native {
                        mirror::bindings_remove(state, address);
                    }
                    queued |= released;
                }
                false
            });
            state.young = young;
        }
        CollectionKind::Major => {
            let young = core::mem::take(&mut state.young);
            for op in young {
                let op = op.as_ptr();
                // SAFETY: listed objects are bound headed objects.
                unsafe {
                    (*mirror::head(op)).link = u32::MAX;
                    if is_native_binding(op) {
                        mirror::list_push(&mut state.natives, op);
                    }
                }
            }
            let dead_natives: Vec<NonNull<PyObject>> = state
                .natives
                .iter()
                .copied()
                .filter(|&op| {
                    // SAFETY: listed objects are bound headed objects.
                    let address = unsafe { (*mirror::head(op.as_ptr())).value.addr() };
                    NonNull::new(address as *mut GcHeader)
                        .is_some_and(|object| !liveness.is_object_live(object))
                })
                .collect();
            for op in dead_natives {
                let op = op.as_ptr();
                // SAFETY: a listed extension block whose companion died.
                unsafe {
                    mirror::list_remove(&mut state.natives, op);
                    if let Some(released) = orphan(op, state, true) {
                        queued |= released;
                    }
                }
            }
            let dead: Vec<(usize, NonNull<PyObject>)> = state
                .bindings
                .iter()
                .filter(|&(&address, _)| {
                    NonNull::new(address as *mut GcHeader)
                        .is_some_and(|object| !liveness.is_object_live(object))
                })
                .map(|(&address, &op)| (address, op))
                .collect();
            for (address, op) in dead {
                // SAFETY: a bound object of a dead x2 object.
                if let Some(released) = unsafe { orphan(op.as_ptr(), state, true) } {
                    mirror::bindings_remove(state, address);
                    queued |= released;
                }
            }
            // SAFETY: the weak sweep of a major collection, after the bindings.
            queued |= unsafe { crate::cycles::sweep_major(state) };
        }
    }
    if queued {
        th.request_poll(Thread::POLL_WEAKREF);
    }
}

/// True for an extension block bound to its companion (listed on `young` or `natives`, never
/// in `bindings`; `mirror::bind`).
///
/// # Safety
/// `op` is a bound headed object; its value is intact (dead values are, during the sweep).
unsafe fn is_native_binding(op: *mut PyObject) -> bool {
    // SAFETY: caller contract.
    Gc::<CObject>::downcast(unsafe { (*mirror::head(op)).value }).is_some()
}

/// Orphans the C object of a dead x2 object: `None` keeps the binding (statics), `Some(queued)`
/// drops it, `queued` when no C code holds the object and it went onto the release list (an
/// extension block is deallocated there through its `tp_dealloc`). With `cyclic` (a major
/// collection), an object C still references is held as cyclic garbage.
unsafe fn orphan(op: *mut PyObject, state: &mut CapiState, cyclic: bool) -> Option<bool> {
    // SAFETY: a valid bound object (caller contract); only its head and, for an extension
    // block, the dead companion's block word (an integer) are written.
    unsafe {
        if !mirror::has_head(op) {
            return None;
        }
        let head = mirror::head(op);
        if (*head).kind == mirror::MirrorKind::Native {
            // Dead objects are intact during the sweep, their types too.
            let companion = Gc::<CObject>::downcast((*head).value)?;
            companion.set_block(0);
            (*head).value = Value::UNBOUND;
            (*head).flags &= !MirrorFlags::BOUND;
        } else {
            (*head).value = Value::UNBOUND;
            (*head).flags = ((*head).flags & !MirrorFlags::BOUND) | MirrorFlags::ORPHAN;
            if (*head).kind == mirror::MirrorKind::Type {
                // The x2 type is freed after the sweep: `type_of_c` must not answer it. C
                // code still using the type object (the `tp_dealloc` of its instances in the
                // same garbage, `PyObject_TypeCheck` against a C base) sees CPython's state
                // after `type_clear`, and `PyType_IsSubtype` walks `tp_base` as CPython's
                // `type_is_subtype_base_chain` does without `tp_mro`.
                (*op.cast::<crate::ffi::PyTypeObject>()).tp_cache = core::ptr::null_mut();
            }
        }
        if (*head).flags & MirrorFlags::X2_REF != 0 {
            // The x2 object died: the binding's reference goes with it.
            (*head).flags &= !MirrorFlags::X2_REF;
            refcnt::set_count(op, refcnt::count(op).saturating_sub(1));
        }
        if refcnt::count(op) == 0 {
            if (*head).flags & MirrorFlags::QUEUED == 0 {
                (*head).flags |= MirrorFlags::QUEUED;
                state.release.push(NonNull::new_unchecked(op));
                return Some(true);
            }
        } else if cyclic {
            crate::cycles::hold_garbage(state, op);
            return Some(true);
        }
    }
    Some(false)
}

/// Queues an immediate mirror whose count reached zero; freed by [`drain`].
///
/// # Safety
/// After [`crate::init`]; `op` is a headed IMMEDIATE mirror with count 0.
pub unsafe fn defer_drain(op: *mut PyObject) {
    // SAFETY: caller contract.
    unsafe {
        let head = mirror::head(op);
        if (*head).flags & MirrorFlags::QUEUED != 0 {
            return;
        }
        (*head).flags |= MirrorFlags::QUEUED;
        crate::thread_data().drain.push(NonNull::new_unchecked(op));
    }
}

/// Frees the drained immediate mirrors that are still unreferenced (revived ones stay).
///
/// Returns whether it freed any mirror.
pub fn drain(rt: &mut Rt) -> bool {
    let thread = crate::active_thread(rt);
    // SAFETY: this block is running under its GIL; only short accesses to its companion.
    let Some(data) = (unsafe { crate::existing_thread_data(thread) }) else {
        return false;
    };
    let mut freed = !data.trash.is_empty() && crate::refcnt::drain_trash(rt);
    loop {
        // SAFETY: the companion exists and no other reference to it is live.
        let Some(op) = (unsafe { crate::thread_data_for(thread) }).drain.pop() else {
            return freed;
        };
        let op = op.as_ptr();
        // SAFETY: queued mirrors stay allocated until processed here.
        unsafe {
            let head = mirror::head(op);
            (*head).flags &= !MirrorFlags::QUEUED;
            if refcnt::count(op) == 0 {
                mirror::retire_immediate(rt, op);
                freed = true;
            }
        }
    }
}

/// Whether [`service`] inside a call scope (depth > 0, so the drain list is not its work)
/// has anything to do: the C exit of every C call checks this before calling it.
#[inline]
pub(crate) fn service_due(state: &crate::CapiState) -> bool {
    !state.servicing
        && (!state.release.is_empty()
            || !state.buffer_releases.is_empty()
            || crate::cycles::has_work(state)
            || crate::runtime::has_pending_calls())
}

/// Releases the C objects queued by the weak sweep, then (when no C call is in progress) the
/// drained immediates. Runs only when no exception is pending; re-entrant calls return at once.
///
/// Returns whether it released or freed any C object (a buffer export, a queued orphan, a
/// drained mirror), so an explicit `gc.collect()` knows to run another pass.
pub fn service(rt: &mut Rt) -> bool {
    // SAFETY: called after init on the interpreter thread.
    let state = unsafe { crate::state() };
    if state.servicing || rt.is_pending() {
        return false;
    }
    let thread = crate::active_thread(rt);
    // SAFETY: this is the running block, and no companion reference is live.
    let drain_due = unsafe { crate::existing_thread_data(thread) }
        .is_some_and(|data| data.depth == 0 && !(data.drain.is_empty() && data.trash.is_empty()));
    if state.release.is_empty()
        && state.buffer_releases.is_empty()
        && !drain_due
        && !crate::cycles::has_work(state)
        && !crate::runtime::has_pending_calls()
    {
        return false;
    }
    state.servicing = true;
    let found = crate::cycles::take_found(state);
    rt.note_capi_cyclic(found);
    let mut released = false;
    crate::runtime::run_pending_calls(rt);
    released |= crate::cycles::clear_garbage(rt);
    loop {
        // SAFETY: as above; the state reference does not outlive this statement.
        if !unsafe { crate::state() }.buffer_releases.is_empty() {
            released = true;
            // SAFETY: on the interpreter thread with nothing pending; may run C release code.
            unsafe { crate::buffer::drain_releases(rt) };
            if rt.is_pending() {
                rt.report_pending_unraisable(
                    Value::NONE,
                    "Exception ignored while releasing a C buffer",
                );
            }
        }
        // SAFETY: as above; the state reference does not outlive this statement.
        let next = unsafe { crate::state() }.release.pop();
        let Some(op) = next else {
            break;
        };
        // SAFETY: queued objects stay allocated until processed here.
        released |= unsafe { release(rt, op.as_ptr()) };
        if rt.is_pending() {
            rt.report_pending_unraisable(
                Value::NONE,
                "Exception ignored while releasing a C object",
            );
        }
    }
    // Drained immediates may still be in use by C code below a nested call (a `gc.collect()`
    // made from C): they are freed only when no C call is in progress.
    // SAFETY: as above.
    if unsafe { crate::existing_thread_data(thread) }.is_some_and(|data| data.depth == 0) {
        released |= drain(rt);
    }
    // SAFETY: as above.
    unsafe { crate::state() }.servicing = false;
    // The main attachment may have polled while another thread was parked in this service.
    crate::runtime::notify_waiting_pending_calls();
    released
}

/// Releases one queued orphan: kept when C revived it, else freed (through `tp_dealloc` for
/// objects with a C payload); true when it was freed.
unsafe fn release(rt: &mut Rt, op: *mut PyObject) -> bool {
    // SAFETY: caller contract.
    unsafe {
        let head = mirror::head(op);
        (*head).flags &= !MirrorFlags::QUEUED;
        if refcnt::count(op) > 0 {
            return false;
        }
        if (*head).flags & MirrorFlags::NATIVE != 0 {
            mirror::dealloc_native(rt, op);
        } else {
            mirror::free_mirror(rt, op);
        }
    }
    true
}

/// A dead value from the finalizer queue with a C payload: a companion (its block) or a value
/// [`mirror::bind`] registered (its NATIVE mirror). Unbinds the C object and, when no C code
/// holds it, runs its deallocator while the value, hence its class, is still alive
/// (`docs/contracts/capi.md` §10.3). Values without a C payload need nothing.
fn finalize(rt: &mut Rt, value: Value) {
    let Some(companion) = Gc::<CObject>::downcast(value) else {
        finalize_native_mirror(rt, value);
        return;
    };
    let op = companion.block() as *mut PyObject;
    if op.is_null() {
        return;
    }
    // SAFETY: a companion's block stays allocated while the companion holds it.
    unsafe {
        if !mirror::has_head(op) {
            return;
        }
        // The finalizer queue already ran the class's `__del__` (tp_finalize): mark it, as
        // CPython's collector does, so `PyObject_CallFinalizerFromDealloc` does not run it again.
        let ty = rt.type_of(companion.value(rt));
        if ty.has_flags(TypeFlags::HAS_FINALIZER) && ty.slot(Slot::Del).is_some() {
            (*mirror::head(op)).flags |= MirrorFlags::FINALIZED;
        }
        companion.set_block(0);
        mirror::unbind(op);
        if refcnt::count(op) > 0 {
            // Resurrected: a non-GC type runs tp_finalize again when it dies again (CPython
            // records FINALIZED only for GC types).
            if (*(*op).ob_type).tp_flags & Py_TPFLAGS_HAVE_GC == 0 {
                (*mirror::head(op)).flags &= !MirrorFlags::FINALIZED;
            }
            return;
        }
        mirror::dealloc_native(rt, op);
    }
    if rt.is_pending() {
        rt.report_pending_unraisable(
            Value::NONE,
            "Exception ignored while deallocating a C object",
        );
    }
}

/// [`finalize`] for a value that is not a companion: releases its NATIVE mirror (the C object
/// of an instance of a Python subclass of a C subtype of a builtin) as `orphan` would have
/// after the collection, now while the value and its class live.
fn finalize_native_mirror(rt: &mut Rt, value: Value) {
    // SAFETY: after init, on the interpreter thread; the mirror is valid while bound.
    unsafe {
        let Some(op) = mirror::lookup(value) else {
            return;
        };
        if !mirror::has_head(op) {
            return;
        }
        let head = mirror::head(op);
        let flags = (*head).flags;
        if flags & MirrorFlags::NATIVE == 0 || flags & MirrorFlags::BOUND == 0 {
            return;
        }
        mirror::unbind(op);
        (*head).flags |= MirrorFlags::ORPHAN;
        if (*head).flags & MirrorFlags::X2_REF != 0 {
            (*head).flags &= !MirrorFlags::X2_REF;
            refcnt::set_count(op, refcnt::count(op).saturating_sub(1));
        }
        if refcnt::count(op) > 0 {
            // C still holds it: `_Py_Dealloc` deallocates it when the count reaches zero.
            return;
        }
        mirror::dealloc_native(rt, op);
    }
    if rt.is_pending() {
        rt.report_pending_unraisable(
            Value::NONE,
            "Exception ignored while deallocating a C object",
        );
    }
}
