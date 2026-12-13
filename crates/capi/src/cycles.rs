//! Reference cycles through C objects: `tp_traverse`-based collection (ADR 0051,
//! `docs/contracts/capi.md` §10.5).
//!
//! A C object's count only counts C references (ADR 0050), so a counted object is a root unless
//! the C references to it are explained by other C objects the collector can see. At every major
//! collection [`report_major`] runs CPython's trial deletion over the C objects: each counted
//! object starts with its count, every reference reported by an *owner* (a `PyObject_GC_Track`ed
//! block's `tp_traverse`, any headed object's pins, a bound tuple mirror's items) is subtracted,
//! and only the objects left with references from outside are roots. The others stay alive only
//! through edges the collector follows: a companion's trace ([`trace_block`]) reports the x2
//! values its block's `tp_traverse` visits, and C-only tracked blocks reached that way are
//! marked `REACHED` and traversed in turn. Pins and tuple items mirror x2 references of their
//! owner's value, so their liveness comes from the x2 graph.
//!
//! Blocks have no write barrier, so the final phase of a major re-traverses every tracked block
//! that is already live (a `REACHED` C-only block or a block whose companion is marked). After
//! the collection (and its finalizer resurrection), counted objects whose value died and C-only
//! tracked blocks never reached are garbage: [`sweep_major`] holds them, and the next service
//! ([`clear_garbage`]) runs their `tp_finalize`, then `tp_clear` and drops their pins, and
//! releases the holds, so the cycle's counts reach zero and `tp_dealloc` runs.

use core::ffi::{c_int, c_void};
use core::ptr::NonNull;
use std::collections::HashSet;

use abi::Value;
use gc::{Roots, TraceMode, Tracer};
use objects::{CObject, Gc, Rt};

use crate::ffi::{Py_TPFLAGS_HAVE_GC, PyObject};
use crate::mirror::{self, MirrorFlags, MirrorKind};
use crate::{CallScope, CapiState, pins, refcnt};

/// Flat open-addressing map from non-zero `PyObject` addresses to trial-deletion reference
/// counts, reused across major collections.
#[derive(Default)]
struct RefMap {
    /// `(address, count)` slots; `address == 0` marks an empty slot. Length is 0 or a power of 2.
    slots: Vec<(usize, i64)>,
    /// Occupied slots.
    len: usize,
    /// `usize::BITS - log2(slots.len())`: Fibonacci hash shift.
    shift: u32,
}

impl RefMap {
    /// Empties the table and sizes it for at least `expected` entries at <= 50% load.
    fn reset(&mut self, expected: usize) {
        self.len = 0;
        let needed = expected.saturating_mul(2).max(16).next_power_of_two();
        if self.slots.len() < needed {
            self.slots.clear();
            self.slots.resize(needed, (0, 0));
            self.shift = usize::BITS - needed.trailing_zeros();
        } else if self.slots.len() > needed.saturating_mul(4) && self.slots.len() > 1024 {
            self.slots.truncate(needed);
            self.slots.shrink_to_fit();
            self.slots.fill((0, 0));
            self.shift = usize::BITS - needed.trailing_zeros();
        } else {
            self.slots.fill((0, 0));
        }
    }

    #[inline]
    const fn hash_slot(&self, address: usize) -> usize {
        #[cfg(target_pointer_width = "64")]
        const MULT: usize = 0x9E37_79B9_7F4A_7C15;
        #[cfg(target_pointer_width = "32")]
        const MULT: usize = 0x9E37_79B9;
        address.wrapping_mul(MULT) >> self.shift
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let new_cap = (self.slots.len() * 2).max(16);
        let old = core::mem::replace(&mut self.slots, vec![(0, 0); new_cap]);
        self.shift = usize::BITS - new_cap.trailing_zeros();
        let mask = new_cap - 1;
        for (addr, count) in old {
            if addr != 0 {
                let mut idx = self.hash_slot(addr);
                while self.slots[idx].0 != 0 {
                    idx = (idx + 1) & mask;
                }
                self.slots[idx] = (addr, count);
            }
        }
    }

    #[inline]
    fn insert(&mut self, address: usize, count: i64) {
        debug_assert!(address != 0);
        if self.slots.is_empty() || (self.len + 1) * 4 > self.slots.len() * 3 {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut idx = self.hash_slot(address);
        loop {
            let entry = &mut self.slots[idx];
            if entry.0 == 0 {
                *entry = (address, count);
                self.len += 1;
                return;
            }
            if entry.0 == address {
                entry.1 = count;
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    #[inline]
    fn add(&mut self, address: usize, delta: i64) {
        if self.len == 0 {
            return;
        }
        let mask = self.slots.len() - 1;
        let mut idx = self.hash_slot(address);
        loop {
            let entry = &mut self.slots[idx];
            if entry.0 == address {
                entry.1 += delta;
                return;
            }
            if entry.0 == 0 {
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    #[inline]
    fn iter(&self) -> impl Iterator<Item = (usize, i64)> + '_ {
        self.slots.iter().copied().filter(|&(addr, _)| addr != 0)
    }
}

/// The collector's view of the C objects (`CapiState::cycles`).
#[derive(Default)]
pub struct CycleState {
    /// `PyObject_GC_Track`ed headed objects; each head's `track` is its index here.
    tracked: Vec<NonNull<PyObject>>,
    /// True from a major collection's first root report until its weak sweep.
    marking: bool,
    /// Garbage found by the last major collection, each held by one reference until
    /// [`clear_garbage`] breaks its cycle.
    garbage: Vec<NonNull<PyObject>>,
    /// C-only blocks among that garbage (they have no x2 object for the census to count).
    found: usize,
    /// Scratch: remaining references of each counted object during trial deletion.
    refs: RefMap,
    /// Scratch: blocks still to traverse.
    stack: Vec<*mut PyObject>,
}

/// Number of C-only blocks the cyclic garbage of the collections since the last call held
/// (`gc.collect()` adds them to the census of x2 objects, as CPython counts every unreachable
/// object).
pub fn take_found(state: &mut CapiState) -> usize {
    core::mem::take(&mut state.cycles.found)
}

/// Whether the C API service has cycle work: C-only blocks to count or garbage to clear.
pub const fn has_work(state: &CapiState) -> bool {
    state.cycles.found != 0 || !state.cycles.garbage.is_empty()
}

/// Tracks the headed object `op` (`PyObject_GC_Track`).
///
/// # Safety
/// After init; `op` is a valid headed object that is not tracked.
pub unsafe fn track(op: *mut PyObject) {
    // SAFETY: caller contract.
    unsafe {
        let tracked = &mut crate::state().cycles.tracked;
        let head = mirror::head(op);
        (*head).flags |= MirrorFlags::TRACKED;
        (*head).track = u32::try_from(tracked.len()).unwrap_or(u32::MAX);
        tracked.push(NonNull::new_unchecked(op));
    }
}

/// Untracks the headed object `op` when it is tracked (`PyObject_GC_UnTrack`).
///
/// # Safety
/// After init; `op` is a valid headed object.
pub unsafe fn untrack(op: *mut PyObject) {
    // SAFETY: caller contract.
    unsafe {
        let head = mirror::head(op);
        if (*head).flags & MirrorFlags::TRACKED == 0 {
            return;
        }
        (*head).flags &= !(MirrorFlags::TRACKED | MirrorFlags::REACHED);
        let index = (*head).track as usize;
        (*head).track = u32::MAX;
        let tracked = &mut crate::state().cycles.tracked;
        if tracked.get(index).is_some_and(|entry| entry.as_ptr() == op) {
            tracked.swap_remove(index);
            if let Some(moved) = tracked.get(index) {
                (*mirror::head(moved.as_ptr())).track = u32::try_from(index).unwrap_or(u32::MAX);
            }
        }
    }
}

/// Records that the tracked object at `op`'s index now lives at `op` (a resized block).
///
/// # Safety
/// After init; `op` is a valid headed object.
pub unsafe fn moved(op: *mut PyObject) {
    // SAFETY: caller contract.
    unsafe {
        let head = mirror::head(op);
        if (*head).flags & MirrorFlags::TRACKED == 0 {
            return;
        }
        let tracked = &mut crate::state().cycles.tracked;
        if let Some(entry) = tracked.get_mut((*head).track as usize) {
            *entry = NonNull::new_unchecked(op);
        }
    }
}

/// Calls `f` with every object the `tp_traverse` of `op` visits, when `op` is a tracked GC
/// object (untracked objects may be half-built, as in CPython).
///
/// # Safety
/// After init; `op` is a valid headed object; `f` does not run C or Python code.
#[inline]
unsafe fn traverse<F: FnMut(*mut PyObject)>(op: *mut PyObject, f: &mut F) {
    /// The `visitproc` handed to `tp_traverse`: forwards directly to `F`.
    unsafe extern "C" fn visit<F: FnMut(*mut PyObject)>(
        object: *mut PyObject,
        arg: *mut c_void,
    ) -> c_int {
        if !object.is_null() {
            // SAFETY: `arg` is `&mut F` passed below, alive during the traversal.
            unsafe { (*arg.cast::<F>())(object) };
        }
        0
    }
    // SAFETY: caller contract; the type pointer is valid while the object exists.
    unsafe {
        let flags = (*mirror::head(op)).flags;
        if flags & MirrorFlags::TRACKED == 0 || flags & MirrorFlags::DEALLOC != 0 {
            return;
        }
        let tp = (*op).ob_type;
        if tp.is_null() || (*tp).tp_flags & Py_TPFLAGS_HAVE_GC == 0 {
            return;
        }
        if let Some(tp_traverse) = (*tp).tp_traverse {
            tp_traverse(op, Some(visit::<F>), core::ptr::from_mut(f).cast());
        }
    }
}

/// Calls `f` with every C reference the headed object `op` owns that trial deletion explains:
/// its `tp_traverse` referents, its pins, and the references a bound mirror's kind holds for
/// its value (tuple items, a type mirror's `tp_mro`/`tp_bases`/`tp_dict`/`tp_base`, ...).
///
/// # Safety
/// As for [`traverse`].
#[inline]
unsafe fn owned<F: FnMut(*mut PyObject)>(op: *mut PyObject, f: &mut F) {
    // SAFETY: caller contract.
    unsafe {
        let head = mirror::head(op);
        let flags = (*head).flags;
        if flags & MirrorFlags::TRACKED != 0 {
            traverse(op, f);
        }
        if !(*head).pins.is_null() {
            pins::visit(op, &mut *f);
        }
        if flags & MirrorFlags::BOUND == 0 {
            return;
        }
        let mut visit = |item: *mut PyObject| {
            if !item.is_null() {
                f(item);
            }
        };
        match (*head).kind {
            MirrorKind::Tuple => {
                let total = usize::try_from((*op.cast::<crate::tuple::PyTupleObject>()).x2_hash)
                    .unwrap_or(0);
                let items = crate::tuple::items(op);
                for index in 0..total {
                    visit(*items.add(index));
                }
            }
            MirrorKind::Slice => {
                let slice = op.cast::<crate::slice::PySliceObject>();
                visit((*slice).start);
                visit((*slice).stop);
                visit((*slice).step);
            }
            MirrorKind::CFunction => {
                let function = op.cast::<crate::ffi::PyCFunctionObject>();
                visit((*function).m_self);
                visit((*function).m_module);
            }
            MirrorKind::DateTime => crate::datetime::visit_owned(op, &mut visit),
            MirrorKind::Descr => crate::descr::visit_owned(op, &mut visit),
            MirrorKind::Code => crate::eval::visit_owned(op, &mut visit),
            MirrorKind::Module => crate::module::visit_owned(op, &mut visit),
            MirrorKind::Type => crate::types::mirror::visit_owned(op, &mut visit),
            _ => {}
        }
    }
}

/// What a C object reached through C references is, for liveness.
enum Referent {
    /// Bound to this x2 value: the collector keeps it (and its block) alive.
    Value(Value),
    /// A tracked C-only block: traversed in turn.
    Block,
    /// Nothing the collector follows (statics, untracked or orphaned objects).
    Other,
}

/// Classifies `op`.
///
/// # Safety
/// `op` is a valid object.
unsafe fn referent(op: *mut PyObject) -> Referent {
    // SAFETY: a valid object; the head exists when `has_head` says so.
    unsafe {
        if !mirror::has_head(op) {
            return Referent::Other;
        }
        let head = mirror::head(op);
        let flags = (*head).flags;
        if flags & MirrorFlags::BOUND != 0 {
            Referent::Value((*head).value)
        } else if flags & MirrorFlags::TRACKED != 0 && flags & MirrorFlags::DEALLOC == 0 {
            Referent::Block
        } else {
            Referent::Other
        }
    }
}

/// Drains `stack` of tracked C-only blocks already marked `REACHED`, traversing everything
/// reachable from them and passing every bound referent's value to `report`.
///
/// # Safety
/// After init; every entry on `stack` is a tracked C-only block; `report` only reports.
#[inline]
unsafe fn drain_reach<F: FnMut(Value)>(stack: &mut Vec<*mut PyObject>, report: &mut F) {
    // SAFETY: caller contract; every pushed object was classified as a tracked block.
    unsafe {
        while let Some(block) = stack.pop() {
            traverse(block, &mut |child| match referent(child) {
                Referent::Value(value) => report(value),
                Referent::Block => {
                    let head = mirror::head(child);
                    if (*head).flags & MirrorFlags::REACHED == 0 {
                        (*head).flags |= MirrorFlags::REACHED;
                        stack.push(child);
                    }
                }
                Referent::Other => {}
            });
        }
    }
}

/// Marks the C-only block `op` `REACHED` and traverses everything reachable from it through
/// C-only blocks, passing every bound referent's value to `report`.
///
/// # Safety
/// After init; `op` is a tracked C-only block; `report` only reports to the collector.
unsafe fn reach<F: FnMut(Value)>(stack: &mut Vec<*mut PyObject>, op: *mut PyObject, report: &mut F) {
    // SAFETY: caller contract.
    unsafe {
        let head = mirror::head(op);
        if (*head).flags & MirrorFlags::REACHED != 0 {
            return;
        }
        (*head).flags |= MirrorFlags::REACHED;
        stack.push(op);
        drain_reach(stack, report);
    }
}

/// Traverses the already live block `op` (re-traversal at the final phase): its bound
/// referents are reported, its C-only referents reached.
///
/// # Safety
/// As for [`reach`], for a live tracked block.
unsafe fn rescan<F: FnMut(Value)>(
    stack: &mut Vec<*mut PyObject>,
    op: *mut PyObject,
    report: &mut F,
) {
    // SAFETY: caller contract.
    unsafe {
        traverse(op, &mut |child| match referent(child) {
            Referent::Value(value) => report(value),
            Referent::Block => {
                let head = mirror::head(child);
                if (*head).flags & MirrorFlags::REACHED == 0 {
                    (*head).flags |= MirrorFlags::REACHED;
                    stack.push(child);
                }
            }
            Referent::Other => {}
        });
        drain_reach(stack, report);
    }
}

/// Calls `f` with every bound C object once: the `bindings`, and the extension blocks bound
/// to their companions, which are only on `natives` and `young`.
///
/// # Safety
/// The lists hold valid headed objects.
unsafe fn for_each_bound(
    bindings: &mirror::BindingMap,
    natives: &[NonNull<PyObject>],
    young: &[NonNull<PyObject>],
    mut f: impl FnMut(*mut PyObject),
) {
    for op in bindings.values().chain(natives) {
        f(op.as_ptr());
    }
    for op in young {
        let op = op.as_ptr();
        // SAFETY: a listed headed object (caller contract).
        let value = unsafe { (*mirror::head(op)).value };
        if Gc::<CObject>::downcast(value).is_some() {
            f(op);
        }
    }
}

/// The major-collection root report of the C objects (see the module docs): trial deletion,
/// then the objects referenced from outside the C objects as roots, and at the final phase
/// the re-traversal of the live tracked blocks.
///
/// # Safety
/// Called by the root report of a major collection (not the verifier's).
pub unsafe fn report_major(state: &mut CapiState, roots: &mut Roots<'_>) {
    let CapiState {
        bindings,
        natives,
        young,
        cycles,
        ..
    } = state;
    let final_phase = cycles.marking;
    cycles.marking = true;
    let CycleState {
        tracked,
        refs,
        stack,
        ..
    } = cycles;
    refs.reset(bindings.len() + natives.len() + young.len() + tracked.len());
    // SAFETY: bound and tracked objects are valid; nothing runs C or Python code here except
    // `tp_traverse`, which only reports references.
    unsafe {
        let c_only = |op: *mut PyObject| (*mirror::head(op)).flags & MirrorFlags::BOUND == 0;
        let mut report = |value: Value| roots.value(value);
        for_each_bound(bindings, natives, young, |op| {
            if mirror::has_head(op) {
                if refcnt::is_immortal(op) {
                    // An immortal object's count cannot drop to zero; root it directly and
                    // keep it out of `refs`.
                    report((*mirror::head(op)).value);
                } else {
                    let count = mirror::c_count(op);
                    if count > 0 {
                        refs.insert(op.addr(), i64::from(count));
                    }
                }
            }
        });
        for &op in tracked.iter() {
            let op = op.as_ptr();
            if c_only(op) {
                if refcnt::is_immortal(op) {
                    reach(stack, op, &mut report);
                } else {
                    let count = refcnt::count(op);
                    if count > 0 {
                        refs.insert(op.addr(), i64::from(count));
                    }
                }
            }
        }
        let mut subtract = |referent: *mut PyObject| {
            if mirror::has_head(referent) && !refcnt::is_immortal(referent) {
                refs.add(referent.addr(), -1);
            }
        };
        for_each_bound(bindings, natives, young, |op| {
            if mirror::has_head(op) {
                owned(op, &mut subtract);
            }
        });
        for &op in tracked.iter() {
            let op = op.as_ptr();
            if c_only(op) {
                owned(op, &mut subtract);
            }
        }
        // A C-only block's reference to its Python class (`subtype_traverse` reports it) stays
        // a root: the block's `tp_dealloc` may run after this collection (as cyclic garbage,
        // in the service), and CPython's heap types outlive their instances.
        for &op in tracked.iter() {
            let op = op.as_ptr();
            if c_only(op) {
                let tp = (*op).ob_type.cast::<PyObject>();
                if !tp.is_null()
                    && mirror::has_head(tp)
                    && !refcnt::is_immortal(tp)
                    && (*mirror::head(tp)).kind == MirrorKind::Type
                {
                    refs.add(tp.addr(), 1);
                }
            }
        }
        for (address, remaining) in refs.iter() {
            if remaining <= 0 {
                continue;
            }
            let op = address as *mut PyObject;
            match referent(op) {
                Referent::Value(value) => report(value),
                Referent::Block => reach(stack, op, &mut report),
                Referent::Other => {}
            }
        }
        if final_phase {
            for &op in tracked.iter() {
                let op = op.as_ptr();
                let head = mirror::head(op);
                let flags = (*head).flags;
                let is_live = if flags & MirrorFlags::BOUND != 0 {
                    roots.is_live((*head).value)
                } else {
                    flags & MirrorFlags::REACHED != 0
                };
                if is_live {
                    let mut report = |value: Value| roots.value(value);
                    rescan(stack, op, &mut report);
                }
            }
        }
    }
}

/// [`objects::cobject::TraceBlock`]: reports the x2 values of the C objects the block's
/// `tp_traverse` visits. While a major collection marks, C-only tracked blocks reached this way
/// are marked `REACHED` and traversed in turn; the census follows them without marking; the
/// verifier sees no C edges (the final phase re-traverses instead of a write barrier).
///
/// # Safety
/// `block` is a live C object; called by the collector on the interpreter thread.
pub unsafe fn trace_block(block: usize, tracer: &mut Tracer) {
    let op = block as *mut PyObject;
    // SAFETY: a live C object (caller contract); the C API is bound while the hook is set.
    unsafe {
        if !mirror::has_head(op) {
            return;
        }
        match tracer.mode() {
            TraceMode::Verify => {}
            TraceMode::Mark => {
                let cycles = &mut crate::state().cycles;
                let marking = cycles.marking;
                let stack = &mut cycles.stack;
                let mut report = |value: Value| tracer.value(value);
                traverse(op, &mut |child| match referent(child) {
                    Referent::Value(value) => report(value),
                    Referent::Block if marking => {
                        let head = mirror::head(child);
                        if (*head).flags & MirrorFlags::REACHED == 0 {
                            (*head).flags |= MirrorFlags::REACHED;
                            stack.push(child);
                        }
                    }
                    Referent::Block | Referent::Other => {}
                });
                if marking {
                    drain_reach(stack, &mut report);
                }
            }
            TraceMode::Census | TraceMode::Snapshot => {
                let mut seen: HashSet<usize> = HashSet::new();
                let mut pending = vec![op];
                while let Some(block) = pending.pop() {
                    traverse(block, &mut |child| match referent(child) {
                        Referent::Value(value) => tracer.value(value),
                        Referent::Block => {
                            if seen.insert(child.addr()) {
                                pending.push(child);
                            }
                        }
                        Referent::Other => {}
                    });
                }
            }
        }
    }
}

/// Holds `op`, a bound object whose value died, as cyclic garbage (one counted reference until
/// [`clear_garbage`]); its value was counted by the census.
///
/// # Safety
/// `op` is a valid headed object.
pub unsafe fn hold_garbage(state: &mut CapiState, op: *mut PyObject) {
    // SAFETY: caller contract.
    unsafe {
        // A tracked block is held once: [`sweep_major`] skips it (and clears the mark).
        let head = mirror::head(op);
        if (*head).flags & MirrorFlags::TRACKED != 0 {
            (*head).flags |= MirrorFlags::REACHED;
        }
        refcnt::incref(op);
        state.cycles.garbage.push(NonNull::new_unchecked(op));
    }
}

/// The end of a major collection's marking (its weak sweep, after finalizer resurrection):
/// holds every tracked C-only block that was never reached as garbage and clears the marks.
/// Returns whether anything was held.
///
/// # Safety
/// Called once by the weak sweep of a major collection, after the bindings were swept.
pub unsafe fn sweep_major(state: &mut CapiState) -> bool {
    let cycles = &mut state.cycles;
    let final_phase = cycles.marking;
    cycles.marking = false;
    let mut found = Vec::new();
    // SAFETY: tracked objects are valid headed objects.
    unsafe {
        for op in &cycles.tracked {
            let head = mirror::head(op.as_ptr());
            let flags = (*head).flags;
            (*head).flags &= !MirrorFlags::REACHED;
            if final_phase
                && flags
                    & (MirrorFlags::BOUND
                        | MirrorFlags::REACHED
                        | MirrorFlags::DEALLOC
                        | MirrorFlags::QUEUED)
                    == 0
                && refcnt::count(op.as_ptr()) > 0
            {
                found.push(op.as_ptr());
            }
        }
        cycles.found += found.len();
        for &op in &found {
            refcnt::incref(op);
            cycles.garbage.push(NonNull::new_unchecked(op));
        }
        !cycles.garbage.is_empty()
    }
}

/// Breaks the cycles of the garbage the last major collection held (CPython's
/// `delete_garbage`): runs each `tp_finalize` not run yet; when none ran, calls each tracked
/// block's `tp_clear`, a type mirror's `tp_mro` (`types::mirror::clear_owned`) and drops each
/// object's pins; then releases the holds, so the objects
/// whose counts reach zero are deallocated. A finalizer may resurrect objects, so a pass that
/// ran one only releases the holds and leaves the rest to the next collection. Returns whether
/// there was garbage.
///
/// Under `gc.DEBUG_SAVEALL` (an explicit collection that keeps its cyclic garbage) nothing is
/// cleared: each object gets its x2 value (a C-only block its companion) for `gc.garbage`
/// ([`crate::take_saved_garbage`]), as CPython saves every unreachable object.
pub fn clear_garbage(rt: &mut Rt) -> bool {
    // SAFETY: after init, on the interpreter thread; the reference ends with the statement.
    let garbage = core::mem::take(&mut unsafe { crate::state() }.cycles.garbage);
    if garbage.is_empty() {
        return false;
    }
    if rt.heap().saves_cyclic_garbage() {
        for op in garbage {
            // SAFETY: a held object; binding it makes its companion, rooted as saved garbage
            // before anything else allocates.
            match unsafe { mirror::value(rt, op.as_ptr()) } {
                // SAFETY: after init, on the interpreter thread.
                Ok(value) => unsafe { crate::state() }.saved_garbage.push(value),
                Err(_) => rt.clear_exception(),
            }
            // SAFETY: the hold taken by `hold_garbage`; the object is bound now (or stays held
            // by its cycle).
            unsafe { refcnt::decref(op.as_ptr()) };
        }
        return true;
    }
    {
        let _scope = CallScope::enter(rt);
        let mut finalized = false;
        for op in &garbage {
            let op = op.as_ptr();
            // SAFETY: held objects stay valid; their types too.
            unsafe {
                let head = mirror::head(op);
                let tp = (*op).ob_type;
                if (*head).flags & MirrorFlags::FINALIZED == 0
                    && (*tp).tp_flags & Py_TPFLAGS_HAVE_GC != 0
                    && let Some(finalize) = (*tp).tp_finalize
                {
                    (*head).flags |= MirrorFlags::FINALIZED;
                    finalize(op);
                    finalized = true;
                    report(rt, "Exception ignored while finalizing a C object");
                }
            }
        }
        if !finalized {
            for op in &garbage {
                let op = op.as_ptr();
                // SAFETY: held objects stay valid while their cycles are broken.
                unsafe {
                    if (*mirror::head(op)).flags & MirrorFlags::TRACKED != 0
                        && let Some(clear) = (*(*op).ob_type).tp_clear
                    {
                        let _ = clear(op);
                        report(rt, "Exception ignored while clearing a C object");
                    }
                    if (*mirror::head(op)).kind == MirrorKind::Type {
                        crate::types::mirror::clear_owned(op);
                    }
                    pins::clear(op);
                }
            }
        }
    }
    for op in garbage {
        // SAFETY: the hold taken by `hold_garbage`.
        unsafe { refcnt::decref(op.as_ptr()) };
        report(rt, "Exception ignored while deallocating a C object");
    }
    true
}

/// Reports a pending exception of collector-driven C code as unraisable.
fn report(rt: &mut Rt, message: &'static str) {
    if rt.is_pending() {
        rt.report_pending_unraisable(Value::NONE, message);
    }
}
