//! The C API's per-interpreter bindings and the C API lock (ADR 0113).
//!
//! Every interpreter that loads an extension gets a [`Binding`]: its `CapiState`, the runtime
//! area's state and its copies of the *regions*, statically allocated C memory whose contents
//! belong to one interpreter (the static type objects, the `PyExc_*` pointers, the `datetime`
//! C API table). Binding an interpreter joins its GIL to the C API lock
//! (`vm::gil::Gil::join`), so the interpreters that use the C API run one at a time. Whenever a
//! thread of another binding takes the lock, [`on_take`] switches: it saves the regions into
//! the binding that ran last, copies the new binding's contents (or the pristine ones) into
//! place and publishes the new binding's globals.

use core::ffi::c_void;
use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::hash::BuildHasherDefault;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use vm::gil::Gil;
use vm::{Interpreter, VmThread};

use crate::CapiState;
use crate::ffi::PyTypeObject;
use crate::image::ImageSection;
use crate::mirror::AddrMap;
use crate::runtime::RuntimeState;

/// One interpreter's binding of the C API.
pub struct Binding {
    /// Unique in the process, never reused (the key of its `GilShared` values).
    pub(crate) id: u64,
    /// The interpreter.
    pub(crate) interp: *mut Interpreter,
    /// Whether it is a main interpreter.
    pub(crate) main: bool,
    /// Its C API state (from `Box::into_raw`, freed by `lib.rs`'s teardown).
    pub(crate) state: *mut CapiState,
    /// The runtime area's state, null before `runtime::init` and after its teardown.
    pub(crate) runtime: *mut RuntimeState,
    /// The contents of each region (by index) while another binding is active; `None` or
    /// missing: the pristine contents.
    saved: Vec<Option<Box<[u8]>>>,
    /// Image bases (`dladdr`'s `dli_fbase`) from which this binding has created a module
    /// (ADR 0205: bindings that already used an image keep its live bytes upon promotion).
    loaded_images: Vec<usize>,
    /// Threads of this binding currently detached (GIL released) inside a candidate image
    /// whose writable data has not been promoted yet (ADR 0205: promotion in another binding
    /// waits for this count to reach zero before modifying live memory).
    candidate_detached: AtomicU32,
}

/// Statically allocated C memory with per-interpreter contents.
///
/// Active regions are pairwise disjoint. A region absorbed into a wider image section keeps
/// its slot with an empty `pristine` slice so earlier indices never shift.
struct Region {
    /// Its address.
    addr: usize,
    /// Its contents before any interpreter wrote it (empty once absorbed into an image).
    pristine: Box<[u8]>,
}

/// Snapshot of a dynamically loaded extension image (`image::snapshot`), kept until a
/// non-checking subinterpreter promotes it to per-binding regions (ADR 0205).
struct ImageEntry {
    /// Writable static data sections captured before `PyInit_*` / `PyModExport_*`.
    sections: Vec<ImageSection>,
    /// Executable code ranges `(start, end)` for return-address candidate/pin scoping.
    code_ranges: Vec<(usize, usize)>,
    /// Whether this image's code ranges are published as a candidate for promotion.
    candidate: bool,
    /// Whether this image's sections have already been promoted into `Registry::regions`.
    promoted: bool,
}

/// Classification of a return address in [`classify_code`] (ADR 0205).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CodeKind {
    /// Not in any candidate or promoted image.
    None,
    /// In a candidate image (loaded without `Py_MOD_PER_INTERPRETER_GIL_SUPPORTED`, not yet
    /// promoted): detaches are counted per binding so promotion never overwrites live data
    /// under a detached thread.
    Candidate,
    /// In an already-promoted per-binding image: detaches pin the C API lock to the active
    /// binding.
    Promoted,
}

/// One executable code range of a candidate or promoted extension image.
#[derive(Clone, Copy)]
struct CodeRange {
    base: usize,
    start: usize,
    end: usize,
    promoted: bool,
}

/// Immutable sorted snapshot of candidate and promoted images' executable code ranges,
/// published lock-free for [`classify_code`].
struct CodeRanges {
    ranges: Box<[CodeRange]>,
}

/// The bindings and regions of the process.
struct Registry {
    /// Live bindings in creation order.
    bindings: Vec<*mut Binding>,
    /// Registered regions (disjoint; empty `pristine` marks an absorbed sub-region).
    regions: Vec<Region>,
    /// Region index by address.
    index: AddrMap<usize>,
    /// Registered static `PyTypeObject` addresses whose records are dropped when a binding
    /// ends (kept separately from `regions` so absorbing a static type into an image section
    /// still drops its record).
    static_types: Vec<usize>,
    /// Dynamically loaded extension images keyed by `dli_fbase`.
    images: AddrMap<ImageEntry>,
    /// Executable code ranges of all candidate and promoted extension images.
    code_ranges: Vec<CodeRange>,
    /// Retired `CodeRanges` snapshots kept alive so lock-free readers never see a freed box.
    #[expect(
        clippy::vec_box,
        reason = "keeps retired CodeRanges heap addresses stable for lock-free CODE_RANGES readers"
    )]
    retired_code_ranges: Vec<Box<CodeRanges>>,
    /// The id the next binding gets.
    next_id: u64,
    /// The C API lock, made by the second binding (or the first promoted image).
    lock: Option<Arc<Gil>>,
}

// SAFETY: the raw binding pointers are only dereferenced by the holder of the C API lock (or,
// for the immutable fields, while the registry keeps the binding alive); the registry mutex
// orders every access to the vectors.
unsafe impl Send for Registry {}

/// The registry; held only for bookkeeping and the copies of a switch, never across a wait.
static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    bindings: Vec::new(),
    regions: Vec::new(),
    index: AddrMap::with_hasher(BuildHasherDefault::new()),
    static_types: Vec::new(),
    images: AddrMap::with_hasher(BuildHasherDefault::new()),
    code_ranges: Vec::new(),
    retired_code_ranges: Vec::new(),
    next_id: 1,
    lock: None,
});

/// The binding whose contents are in place (the one whose thread holds the C API lock, or the
/// one that held it last), or null.
static ACTIVE: AtomicPtr<Binding> = AtomicPtr::new(null_mut());

/// Lock-free view of all candidate and promoted images' executable code ranges, or null when
/// none have been registered.
static CODE_RANGES: AtomicPtr<CodeRanges> = AtomicPtr::new(null_mut());

/// Number of bindings currently waiting to promote an image (ADR 0205: new candidate detaches
/// yield until promotion finishes so a tight GIL-released loop cannot starve promotion).
static PROMOTING: AtomicU32 = AtomicU32::new(0);

/// Synchronization for waiting until other bindings' `candidate_detached` counts drop to zero
/// (during promotion) and until `PROMOTING` drops to zero (for yielding candidate detaches).
/// Lock order: `DETACH_WAIT_LOCK` before `REGISTRY`; never held across a GIL wait.
static DETACH_WAIT_LOCK: Mutex<()> = Mutex::new(());
static DETACH_WAIT_CV: Condvar = Condvar::new();

/// The registry, also after a thread panicked while holding it.
fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The active binding, or null.
pub fn active() -> *mut Binding {
    ACTIVE.load(Ordering::Acquire)
}

/// Binds `vm` (not bound yet, its GIL held by the caller): registers a binding with `state`
/// and makes it active. The C API lock exists from the second binding of the process on: the
/// binding that makes it joins the GIL of the one bound before (the only one) and then its
/// own; later bindings join their own. A process that binds one interpreter never has the
/// lock. Returns whether it is the first binding of the process.
pub fn create(vm: &VmThread, state: *mut CapiState) -> bool {
    let main = vm::interpreters::is_main(vm);
    let interp = vm.interpreter_ptr();
    let me = vm.threads().active();
    let (binding, lock, first, earlier) = {
        let mut registry = registry();
        let first = registry.bindings.is_empty();
        // The second binding makes the lock, held by this thread until the earlier binding's
        // GIL is joined: bindings made meanwhile wait for it.
        let earlier = if registry.lock.is_none() {
            registry.bindings.first().map(|&earlier| {
                // SAFETY: a registered binding is live, and so is its interpreter.
                let gil = Arc::clone(unsafe { (*(*earlier).interp).gil() });
                (gil, earlier.expose_provenance())
            })
        } else {
            None
        };
        if earlier.is_some() {
            registry.lock = Some(Arc::new(Gil::new(me)));
        }
        let id = registry.next_id;
        registry.next_id += 1;
        let binding = Box::into_raw(Box::new(Binding {
            id,
            interp,
            main,
            state,
            runtime: null_mut(),
            saved: Vec::new(),
            loaded_images: Vec::new(),
            candidate_detached: AtomicU32::new(0),
        }));
        registry.bindings.push(binding);
        (binding, registry.lock.clone(), first, earlier)
    };
    let token = binding.expose_provenance();
    let Some(lock) = lock else {
        // SAFETY: the only binding: nothing else runs C code.
        unsafe { on_take(token) };
        return first;
    };
    // The earlier binding's threads do not take the lock before the join, and this thread
    // waits for nothing else they hold. An earlier interpreter whose GIL finalizes has run its
    // last C code (its teardown hooks precede `Gil::retire`): the lock stays held here.
    let still_held = earlier.is_some_and(|(gil, earlier_token)| {
        !gil.join_from(Arc::clone(&lock), earlier_token, on_take, me)
    });
    if !still_held {
        lock.take_for(me, token);
    }
    // SAFETY: the calling thread holds the C API lock and the binding is registered.
    unsafe { on_take(token) };
    vm.gil().join(lock, token, on_take);
    first
}

/// The joined-lock hook ([`Gil::join`]): makes the binding `token` active on the thread that
/// just took the C API lock.
///
/// # Safety
/// `token` is a live binding's exposed address; the caller holds the C API lock.
unsafe fn on_take(token: usize) {
    let to = ptr::with_exposed_provenance_mut::<Binding>(token);
    let from = ACTIVE.load(Ordering::Acquire);
    if from != to {
        // SAFETY: caller contract; `from` is null or a live binding (a binding leaves the
        // active slot before it is freed).
        unsafe { switch(from, to) };
    }
}

/// Saves the regions into `from` (when non-null), puts `to`'s contents in place (null: the
/// pristine contents) and publishes `to`'s globals.
///
/// # Safety
/// The caller holds the C API lock; `from` and `to` are null or live bindings.
unsafe fn switch(from: *mut Binding, to: *mut Binding) {
    let registry = registry();
    for (index, region) in registry.regions.iter().enumerate() {
        let len = region.pristine.len();
        if len == 0 {
            continue;
        }
        let place = ptr::with_exposed_provenance_mut::<u8>(region.addr);
        // SAFETY: a region is registered C memory of `len` bytes that only the holder of the
        // C API lock reads or writes; the bindings are live (caller contract).
        unsafe {
            if !from.is_null() {
                let saved = &mut (*from).saved;
                if saved.len() <= index {
                    saved.resize_with(index + 1, || None);
                }
                let copy = saved[index].get_or_insert_with(|| vec![0; len].into_boxed_slice());
                ptr::copy_nonoverlapping(place, copy.as_mut_ptr(), len);
            }
            let source = if to.is_null() {
                &region.pristine
            } else {
                let saved = &(*to).saved;
                saved
                    .get(index)
                    .and_then(Option::as_ref)
                    .unwrap_or(&region.pristine)
            };
            ptr::copy_nonoverlapping(source.as_ptr(), place, len);
        }
    }
    drop(registry);
    publish(to);
}

/// Publishes the globals of `to` (null: none).
fn publish(to: *mut Binding) {
    ACTIVE.store(to, Ordering::Release);
    if to.is_null() {
        crate::publish(null_mut(), null_mut(), 0);
        crate::runtime::publish(null_mut());
    } else {
        // SAFETY: a live binding (caller contract of `switch`).
        let binding = unsafe { &*to };
        crate::publish(binding.state, binding.interp, binding.id);
        crate::runtime::publish(binding.runtime);
    }
}

/// Registers `len` bytes at `addr` as a region (once; later calls do nothing), capturing its
/// current contents as the pristine ones. Code that writes per-interpreter contents into
/// static memory registers it before its first write.
///
/// # Safety
/// `addr` is statically allocated memory of `len` bytes, written only by the holder of the
/// C API lock.
pub unsafe fn region(addr: *mut u8, len: usize, is_type: bool) {
    let mut registry = registry();
    let key = addr.expose_provenance();
    if is_type && !registry.static_types.contains(&key) {
        registry.static_types.push(key);
    }
    if registry.index.contains_key(&key) {
        return;
    }
    let end = key.saturating_add(len);
    if registry.regions.iter().any(|existing| {
        let existing_len = existing.pristine.len();
        existing_len > 0 && key >= existing.addr && end <= existing.addr.saturating_add(existing_len)
    }) {
        return;
    }
    // SAFETY: caller contract.
    let pristine = unsafe { core::slice::from_raw_parts(addr, len) }.into();
    let index = registry.regions.len();
    registry.regions.push(Region {
        addr: key,
        pristine,
    });
    registry.index.insert(key, index);
}

/// Captures the pristine writable static data of the extension image defining `symbol`, right
/// after `dlopen` and before `PyInit_*` / `PyModExport_*` runs (ADR 0205). Subsequent loads of
/// the same image keep the original snapshot. Returns the image's base address key, if found.
///
/// # Safety
/// `symbol` is a valid function address in a loaded extension shared library.
pub unsafe fn snapshot_image(symbol: *const c_void) -> Option<usize> {
    let base = crate::image::base_of(symbol)?;
    if registry().images.contains_key(&base) {
        return Some(base);
    }
    // SAFETY: forwarded caller contract.
    let snapshot = unsafe { crate::image::snapshot(symbol) }?;
    let mut registry = registry();
    registry.images.entry(snapshot.base).or_insert(ImageEntry {
        sections: snapshot.sections,
        code_ranges: snapshot.code_ranges,
        candidate: false,
        promoted: false,
    });
    Some(snapshot.base)
}

/// Publishes the updated `registry.code_ranges` snapshot for lock-free [`classify_code`].
fn publish_code_ranges(registry: &mut Registry) {
    registry.code_ranges.sort_by_key(|range| range.start);
    let published = Box::into_raw(Box::new(CodeRanges {
        ranges: registry.code_ranges.clone().into_boxed_slice(),
    }));
    let previous = CODE_RANGES.swap(published, Ordering::AcqRel);
    if !previous.is_null() {
        // Keep retired snapshots alive so lock-free readers never see a freed box.
        // SAFETY: allocated by `Box::into_raw` above.
        registry
            .retired_code_ranges
            .push(unsafe { Box::from_raw(previous) });
    }
}

/// Publishes extension image `base`'s executable code ranges as a promotion candidate when a
/// multi-phase module without `Py_MOD_PER_INTERPRETER_GIL_SUPPORTED` is created in any binding
/// (including main), so GIL-released detaches from it are counted even before a C API lock
/// exists or promotion occurs (ADR 0205).
pub fn register_candidate_image(base: usize) {
    let mut registry = registry();
    let code_ranges = {
        let Some(entry) = registry.images.get_mut(&base) else {
            return;
        };
        if entry.candidate || entry.promoted {
            return;
        }
        entry.candidate = true;
        entry.code_ranges.clone()
    };
    if code_ranges.is_empty() {
        return;
    }
    for (start, end) in code_ranges {
        registry.code_ranges.push(CodeRange {
            base,
            start,
            end,
            promoted: false,
        });
    }
    publish_code_ranges(&mut registry);
}

/// Records that the active binding has created a module from extension image `base` (ADR 0205).
pub fn mark_image_used(base: usize) {
    let active = active();
    if active.is_null() {
        return;
    }
    let _registry = registry();
    // SAFETY: the active binding is live; only the holder of the C API lock writes it.
    let loaded = unsafe { &mut (*active).loaded_images };
    if !loaded.contains(&base) {
        loaded.push(base);
    }
}

/// Whether any live binding other than `active` currently has a thread detached inside a
/// candidate image.
fn has_other_candidate_detached(registry: &Registry, active: *mut Binding) -> bool {
    registry.bindings.iter().any(|&binding| {
        binding != active
            // SAFETY: registered bindings stay live while `registry` is held.
            && unsafe { &*binding }.candidate_detached.load(Ordering::Acquire) > 0
    })
}

/// Releases the promoting flag and wakes any candidate detaches waiting on promotion.
struct PromotingGuard {
    armed: bool,
}

impl PromotingGuard {
    fn arm(&mut self) {
        if !self.armed {
            PROMOTING.fetch_add(1, Ordering::SeqCst);
            self.armed = true;
        }
    }
}

impl Drop for PromotingGuard {
    fn drop(&mut self) {
        if self.armed {
            PROMOTING.fetch_sub(1, Ordering::SeqCst);
            let _guard = DETACH_WAIT_LOCK
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            DETACH_WAIT_CV.notify_all();
        }
    }
}

/// Blocks (without holding any GIL or `REGISTRY`) until every live binding other than
/// `active_addr` has `candidate_detached == 0`.
fn wait_until_other_detached_zero(active_addr: usize) {
    let active = ptr::with_exposed_provenance_mut::<Binding>(active_addr);
    let mut guard = DETACH_WAIT_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    while has_other_candidate_detached(&registry(), active) {
        guard = DETACH_WAIT_CV
            .wait(guard)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// Promotes extension image `base`'s writable static data into per-binding regions (ADR 0205):
/// waits (releasing the GIL and C API lock) while any other binding has a thread detached in a
/// candidate image so live memory is never modified under a running GIL-released thread; then,
/// holding the C API lock with all other bindings' counts at zero, saves existing users' live
/// bytes (with absorbed sub-regions overlaid) and restores pristine bytes for a fresh binding.
pub fn promote_image(vm: &mut VmThread, base: usize) {
    let active = active();
    if active.is_null() {
        return;
    }
    let mut promoting = PromotingGuard { armed: false };
    let mut registry = loop {
        let guard = registry();
        let already_promoted = match guard.images.get(&base) {
            Some(entry) => entry.promoted,
            None => return,
        };
        if already_promoted {
            return;
        }
        if !has_other_candidate_detached(&guard, active) {
            break guard;
        }
        drop(guard);
        promoting.arm();
        let active_addr = active.expose_provenance();
        // Release this interpreter's GIL and the C API lock so the detached thread can
        // restore and drop its `candidate_detached` count to zero.
        vm.allow_threads(move || wait_until_other_detached_zero(active_addr));
    };

    let (sections, code_ranges, was_candidate) = {
        let entry = registry.images.get_mut(&base).expect("checked above");
        let was_candidate = entry.candidate;
        entry.candidate = true;
        entry.promoted = true;
        (
            core::mem::take(&mut entry.sections),
            entry.code_ranges.clone(),
            was_candidate,
        )
    };
    // Ensure a C API lock exists so `PyEval_SaveThread` can pin even if this non-checking
    // subinterpreter is the process's first binding (e.g. a PEP 793 `PyModExport_*` module).
    let new_lock = if registry.lock.is_none() {
        let lock = Arc::new(Gil::new(vm.threads().active()));
        registry.lock = Some(Arc::clone(&lock));
        Some(lock)
    } else {
        None
    };

    // SAFETY: the active binding is live and this thread holds the C API lock (or is the sole
    // binding).
    let active_used = unsafe { &*active }.loaded_images.contains(&base);
    let other_users: Vec<*mut Binding> = registry
        .bindings
        .iter()
        .copied()
        // SAFETY: registered bindings are live; we hold the registry mutex and the C API lock.
        .filter(|&binding| binding != active && unsafe { &*binding }.loaded_images.contains(&base))
        .collect();

    for section in sections {
        let sec_addr = section.addr;
        let sec_len = section.pristine.len();
        if sec_len == 0 {
            continue;
        }
        let sec_end = sec_addr.saturating_add(sec_len);
        let absorbed: Vec<(usize, usize, usize)> = registry
            .regions
            .iter()
            .enumerate()
            .filter_map(|(idx, region)| {
                let r_len = region.pristine.len();
                (r_len > 0
                    && region.addr >= sec_addr
                    && region.addr.saturating_add(r_len) <= sec_end)
                    .then_some((idx, region.addr, r_len))
            })
            .collect();

        // Snapshot live memory for any binding that already used this image before promotion.
        let live_bytes = if other_users.is_empty() {
            Vec::new()
        } else {
            // SAFETY: live writable static data section of this mapped extension image.
            unsafe {
                core::slice::from_raw_parts(ptr::with_exposed_provenance::<u8>(sec_addr), sec_len)
            }
            .to_vec()
        };

        let new_idx = registry.regions.len();
        registry.regions.push(Region {
            addr: sec_addr,
            pristine: section.pristine,
        });
        registry.index.insert(sec_addr, new_idx);

        // Bindings that already used this image keep its current bytes, with their own saved
        // copies of any absorbed sub-regions (static types, `_PyArg_Parser`) overlaid.
        for &binding in &other_users {
            let mut copy = live_bytes.clone().into_boxed_slice();
            for &(r_idx, r_addr, r_len) in &absorbed {
                // SAFETY: live binding; caller holds the C API lock and registry mutex.
                let sub_src: &[u8] = unsafe { &(*binding).saved }
                    .get(r_idx)
                    .and_then(Option::as_ref)
                    .map_or(&registry.regions[r_idx].pristine, Box::as_ref);
                let off = r_addr - sec_addr;
                copy[off..off + r_len].copy_from_slice(sub_src);
            }
            // SAFETY: live binding.
            let saved = unsafe { &mut (*binding).saved };
            if saved.len() <= new_idx {
                saved.resize_with(new_idx + 1, || None);
            }
            saved[new_idx] = Some(copy);
        }

        // Tombstone absorbed sub-regions so `switch` never copies overlapping ranges.
        for &(r_idx, _, _) in &absorbed {
            registry.regions[r_idx].pristine = Box::new([]);
            for &binding in &registry.bindings {
                // SAFETY: live binding.
                if let Some(slot) = unsafe { &mut *binding }.saved.get_mut(r_idx) {
                    *slot = None;
                }
            }
        }

        // A binding that never used this image starts from the pristine bytes.
        if !active_used {
            let place = ptr::with_exposed_provenance_mut::<u8>(sec_addr);
            // SAFETY: live writable static data section; this thread holds the C API lock and
            // no other binding has a thread detached in any candidate image.
            unsafe {
                ptr::copy_nonoverlapping(registry.regions[new_idx].pristine.as_ptr(), place, sec_len);
            }
        }
    }

    if !code_ranges.is_empty() {
        if was_candidate {
            for range in &mut registry.code_ranges {
                if range.base == base {
                    range.promoted = true;
                }
            }
        } else {
            for (start, end) in code_ranges {
                registry.code_ranges.push(CodeRange {
                    base,
                    start,
                    end,
                    promoted: true,
                });
            }
        }
        publish_code_ranges(&mut registry);
    }

    drop(registry);
    if let Some(lock) = new_lock {
        vm.gil().join(lock, active.expose_provenance(), on_take);
    }
    drop(promoting);
}

/// Classifies `pc` against the lock-free table of candidate and promoted extension images
/// (ADR 0205). Returns [`CodeKind::None`] in a single atomic load when no candidate or
/// promoted image has been registered.
pub fn classify_code(pc: usize) -> CodeKind {
    let ptr = CODE_RANGES.load(Ordering::Acquire);
    if ptr.is_null() {
        return CodeKind::None;
    }
    // SAFETY: published `CodeRanges` boxes remain live for the lifetime of the process.
    let ranges = unsafe { &(*ptr).ranges };
    for range in ranges {
        if pc >= range.start && pc < range.end {
            return if range.promoted {
                CodeKind::Promoted
            } else {
                CodeKind::Candidate
            };
        }
    }
    CodeKind::None
}

/// Fallback classification for architectures without return-address capture in
/// `PyEval_SaveThread`: `Promoted` if any image is promoted, else `Candidate` if any candidate
/// image exists, else `None`.
#[cfg(not(any(
    all(target_arch = "aarch64", unix),
    all(target_arch = "x86_64", unix)
)))]
pub fn fallback_code_kind() -> CodeKind {
    let ptr = CODE_RANGES.load(Ordering::Acquire);
    if ptr.is_null() {
        return CodeKind::None;
    }
    // SAFETY: published `CodeRanges` boxes remain live for the lifetime of the process.
    let ranges = unsafe { &(*ptr).ranges };
    if ranges.iter().any(|range| range.promoted) {
        CodeKind::Promoted
    } else if !ranges.is_empty() {
        CodeKind::Candidate
    } else {
        CodeKind::None
    }
}

/// Whether any binding is currently waiting to promote an image.
pub fn is_promoting() -> bool {
    PROMOTING.load(Ordering::Acquire) > 0
}

/// Blocks (without holding any GIL) until every in-progress promotion finishes.
pub fn wait_for_promotion() {
    let mut guard = DETACH_WAIT_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    while PROMOTING.load(Ordering::Acquire) > 0 {
        guard = DETACH_WAIT_CV
            .wait(guard)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// Records that the active binding is detaching a thread from a candidate image; returns the
/// binding pointer to pass to [`leave_candidate_detach`] on restore.
pub fn enter_candidate_detach() -> *mut Binding {
    let active = active();
    if active.is_null() {
        return null_mut();
    }
    // SAFETY: the calling thread holds this binding's GIL, so `active` stays live until
    // `leave_candidate_detach` runs on restore.
    unsafe { &*active }
        .candidate_detached
        .fetch_add(1, Ordering::AcqRel);
    active
}

/// Undoes [`enter_candidate_detach`] after the thread has reacquired its GIL, waking any
/// binding waiting to promote an image.
///
/// # Safety
/// `binding` is a non-null pointer returned by [`enter_candidate_detach`] for this thread's
/// binding, which is still live.
pub unsafe fn leave_candidate_detach(binding: *mut Binding) {
    // SAFETY: caller contract.
    let prev = unsafe { &*binding }
        .candidate_detached
        .fetch_sub(1, Ordering::SeqCst);
    if prev == 1 && PROMOTING.load(Ordering::SeqCst) > 0 {
        let _guard = DETACH_WAIT_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        DETACH_WAIT_CV.notify_all();
    }
}

/// Registers the static type object `tp` as a region ([`region`]).
///
/// # Safety
/// `tp` is a statically allocated type object.
pub unsafe fn static_type(tp: *mut PyTypeObject) {
    // SAFETY: forwarded caller contract.
    unsafe { region(tp.cast(), size_of::<PyTypeObject>(), true) };
}

/// Records the runtime area's state of the active binding (null at its teardown).
pub fn set_runtime(runtime: *mut RuntimeState) {
    let binding = active();
    if !binding.is_null() {
        // The registry orders this write with the readers of other threads.
        let _registry = registry();
        // SAFETY: the active binding is live; only the holder of the C API lock writes it.
        unsafe { (*binding).runtime = runtime };
    }
}

/// The number of live bindings.
pub fn count() -> usize {
    registry().bindings.len()
}

/// The runtime states of the live bindings in CPython's interpreter list order
/// (`PyInterpreterState_Head`/`Next`): the newest subinterpreter first, the main interpreter
/// last.
pub fn runtimes() -> Vec<*mut RuntimeState> {
    let registry = registry();
    let mut ordered: Vec<*mut Binding> = registry.bindings.iter().rev().copied().collect();
    // SAFETY: registered bindings are live.
    ordered.sort_by_key(|&binding| unsafe { (*binding).main });
    ordered
        .into_iter()
        // SAFETY: as above.
        .map(|binding| unsafe { (*binding).runtime })
        .filter(|runtime| !runtime.is_null())
        .collect()
}

/// The runtime state of `interp`, if it has a live C API binding.
pub fn runtime_of(interp: *mut Interpreter) -> Option<*mut RuntimeState> {
    registry()
        .bindings
        .iter()
        // SAFETY: registered bindings are live.
        .map(|&binding| unsafe { &*binding })
        .find(|binding| binding.interp == interp)
        .map(|binding| binding.runtime)
        .filter(|runtime| !runtime.is_null())
}

/// Ends the active binding, which is `vm`'s (its last teardown step, with its GIL and the C
/// API lock held): a subinterpreter's static type records are dropped and the pristine
/// contents put back (a main interpreter's are left in place, as at CPython's exit); the
/// binding leaves the registry and the lock.
pub fn destroy(vm: &VmThread) {
    let binding = active();
    if binding.is_null() {
        return;
    }
    // SAFETY: the active binding is live; this thread holds the C API lock.
    let (id, main) = unsafe { ((*binding).id, (*binding).main) };
    if !main {
        let types: Vec<usize> = registry().static_types.clone();
        for addr in types {
            // SAFETY: a registered static type object holding this binding's contents.
            unsafe { crate::types::drop_record(ptr::with_exposed_provenance_mut(addr)) };
        }
        // SAFETY: this thread holds the C API lock; the binding's contents are dropped.
        unsafe { switch(null_mut(), null_mut()) };
    }
    publish(null_mut());
    registry().bindings.retain(|&live| live != binding);
    crate::forget_shared(id);
    if let Some(lock) = vm.gil().leave() {
        lock.release(vm.threads().active(), false);
    }
    // SAFETY: made by `Box::into_raw` in `create`; it left the registry and the active slot.
    drop(unsafe { Box::from_raw(binding) });
}

/// The child of `fork()`, after `vm` replaced its GIL with a fresh one held by the forking
/// thread, the only thread left: the runtime area of `vm`'s binding uses the new GIL, and when
/// the C API lock exists, a thread that vanished may have held its mutex, so the bound
/// interpreters' GILs join a fresh lock, held by the forking thread when `vm` is bound (it held
/// the old one then, and its binding is the active one) and free otherwise.
pub fn after_fork_child(vm: &VmThread) {
    let me = vm.threads().active();
    let interp = vm.interpreter_ptr();
    let mut registry = registry();
    let own = registry
        .bindings
        .iter()
        .copied()
        // SAFETY: registered bindings are live.
        .find(|&binding| unsafe { (*binding).interp } == interp);
    if let Some(binding) = own {
        // SAFETY: as above; the child has one thread.
        let runtime = unsafe { (*binding).runtime };
        if !runtime.is_null() {
            // SAFETY: a live runtime state of `vm`'s binding.
            unsafe { crate::runtime::after_fork_gil(runtime, vm.gil()) };
        }
    }
    if registry.lock.is_none() {
        return;
    }
    let lock = Arc::new(if own.is_some() {
        Gil::new(me)
    } else {
        Gil::unlocked()
    });
    registry.lock = Some(Arc::clone(&lock));
    let bindings = registry.bindings.clone();
    drop(registry);
    for binding in bindings {
        // SAFETY: registered bindings are live; their interpreters outlive them. No thread
        // but this one exists in the child, so no other thread reads the joins replaced here.
        let target = unsafe { &*(*binding).interp };
        target
            .gil()
            .join(Arc::clone(&lock), binding.expose_provenance(), on_take);
    }
}
