//! CPython 3.15 C API for x2 (`docs/contracts/capi.md`).
//!
//! Native extensions compiled against `capi/include` see every x2 value through a C object:
//! a *mirror* (a `PyObject` header plus the fields of the CPython struct the headers keep,
//! preceded by a [`mirror::MirrorHead`]) for x2 values, a C block with a
//! [`objects::CObject`] companion for instances of extension types, and statically allocated
//! objects for the singletons and builtin types. This module holds the interpreter binding
//! ([`init`]), the runtime access of exported functions ([`rt`]) and the call scopes every
//! x2-to-C transition enters ([`CallScope`]).

pub(crate) mod abstract_;
pub(crate) mod binding;
pub mod boolobject;
pub mod buffer;
pub mod buildvalue;
pub mod bytearray;
pub mod bytes;
pub mod call;
pub mod capsule;
pub mod cfunction;
pub mod codecs;
pub mod complex;
pub mod descr;
pub mod dynload;
pub mod errors;
pub mod exceptions;
pub mod exports;
pub mod ffi;
pub mod float;
pub mod format;
pub mod gc_hooks;
pub mod getargs;
pub(crate) mod globals;
pub(crate) mod image;
pub(crate) mod import;
pub mod long;
pub mod memoryview;
pub mod mirror;
pub(crate) mod module;
pub mod number;
pub(crate) mod object;
pub mod pins;
pub mod refcnt;
pub(crate) mod slice;
pub mod statics;
pub(crate) mod sys;
pub mod traceback;
pub mod types;
pub mod unicode;
pub mod warnings;
pub(crate) mod weakref;

pub use globals::sync_flags;
pub mod alloc;
pub mod cell;
pub mod context;
pub(crate) mod cycles;
pub(crate) mod datetime;
pub mod datetime_fields;
pub mod dict;
pub(crate) mod eval;
pub mod fileobject;
pub mod list;
pub mod x2exec;
pub mod mem;
pub mod monitoring;
pub mod pyos;
pub(crate) mod runtime;
pub mod set;
pub mod sysconfig;
pub mod tracemalloc;
pub mod tuple;

use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicPtr, Ordering};
use std::io::{self, Write};

use abi::Value;
use objects::{CObject, Gc, PyResult, Rt, cobject};
use vm::gil;
use vm::threads::ThreadState;
use vm::{Interpreter, VmThread};

use crate::mirror::{AddrMap, KindOps, MirrorKind, NativeSize, TypeToC};

/// The C API state of the active binding.
static STATE: AtomicPtr<CapiState> = AtomicPtr::new(null_mut());

/// The interpreter of the active binding (identity only).
static BOUND: AtomicPtr<Interpreter> = AtomicPtr::new(null_mut());

/// The young-list position and both epochs at entry to the innermost call scope.
#[derive(Clone, Copy)]
struct CallMark {
    young: u64,
    switches: u64,
}

/// C state of one registered thread block, allocated on its first C use.
pub(crate) struct ThreadData {
    record: *mut runtime::Record,
    /// The innermost active [`CallScope`]'s runtime reborrow for this attachment, or null.
    rt: *mut Rt,
    drain: Vec<ptr::NonNull<ffi::PyObject>>,
    dealloc_depth: u32,
    trash: Vec<ptr::NonNull<ffi::PyObject>>,
    depth: u32,
    mark: CallMark,
}

impl ThreadData {
    const fn new() -> Self {
        Self {
            record: null_mut(),
            rt: null_mut(),
            drain: Vec::new(),
            dealloc_depth: 0,
            trash: Vec::new(),
            depth: 0,
            mark: CallMark {
                young: u64::MAX,
                switches: 0,
            },
        }
    }
}

/// Returns the C companion if one was installed.
///
/// # Safety
/// `thread` is live under its interpreter's GIL; no other reference to the companion is live.
unsafe fn existing_thread_data<'a>(thread: *const ThreadState) -> Option<&'a mut ThreadData> {
    // SAFETY: caller contract; this crate is the sole user of the companion hook.
    unsafe { (*thread).capi_thread_data().cast::<ThreadData>().as_mut() }
}

/// Returns this block's companion, installing it if necessary.
///
/// # Safety
/// As for [`existing_thread_data`].
unsafe fn thread_data_for<'a>(thread: *const ThreadState) -> &'a mut ThreadData {
    // SAFETY: caller contract.
    if let Some(data) = unsafe { existing_thread_data(thread) } {
        return data;
    }
    let data = Box::into_raw(Box::new(ThreadData::new()));
    // SAFETY: the slot was empty; the registered thread now owns this allocation.
    unsafe {
        (*thread).set_capi_thread_data(data.cast(), drop_thread_data);
        &mut *data
    }
}

/// Installs/fetches `thread`'s companion and caches it in `state`.
///
/// # Safety
/// `thread` is live and registered in `state`'s binding under the GIL; no other reference to its
/// companion is live.
#[cold]
#[inline(never)]
unsafe fn cache_thread_data<'a>(
    state: &mut CapiState,
    thread: *mut ThreadState,
) -> &'a mut ThreadData {
    // SAFETY: caller contract.
    let data = unsafe { thread_data_for(thread) };
    state.cached_thread = thread;
    state.cached_data = ptr::from_mut(data);
    data
}

/// Drops the companion's Rust storage, without touching C objects or calling Python.
unsafe fn drop_thread_data(data: *mut ()) {
    // SAFETY: installed by `thread_data_for`; the thread block drops it once.
    drop(unsafe { Box::from_raw(data.cast::<ThreadData>()) });
}

/// Clears `state`'s cached companion pointer when `thread` exits or is unregistered.
pub(crate) fn forget_cached_thread(thread: *mut ThreadState) {
    let state = STATE.load(Ordering::Relaxed);
    if !state.is_null() {
        // SAFETY: called under the GIL while the binding is active.
        let state = unsafe { &mut *state };
        if state.cached_thread == thread {
            state.cached_thread = null_mut();
            state.cached_data = null_mut();
        }
    }
}

/// The running block's companion for a short access under the GIL.
///
/// # Safety
/// The caller does not hold another reference to the companion or keep this one across calls
/// into C or Python.
#[inline]
unsafe fn thread_data<'a>() -> &'a mut ThreadData {
    let bound = BOUND.load(Ordering::Acquire);
    if !bound.is_null() {
        // SAFETY: `bound` is the active binding's live interpreter.
        let threads = unsafe { (*bound).threads() };
        if !threads.several() {
            let active = threads.active();
            if !active.is_null() {
                debug_assert!(gil::holds_gil(), "C API use without the GIL");
                debug_assert_eq!(gil::current_thread_state(), active);
                // SAFETY: active binding's state and sole running thread under its GIL.
                let state = unsafe { state() };
                if state.cached_thread == active {
                    // SAFETY: `cached_data` belongs to the live `active` block.
                    return unsafe { &mut *state.cached_data };
                }
                // SAFETY: as above.
                return unsafe { cache_thread_data(state, active) };
            }
        }
    }
    // SAFETY: `running_thread` checks the attachment and GIL, caller excludes other references.
    unsafe { thread_data_for(running_thread()) }
}

/// Process-wide state of the C API interpreter (`docs/contracts/capi.md` §3.1).
pub struct CapiState {
    /// x2 heap object address → its C object (mirror, extension block, static type).
    pub(crate) bindings: mirror::BindingMap,
    /// Live borrowed-reference tables, indexed once per table for `sys.getrefcount`.
    /// Includes C-only owners that have no binding.
    pub(crate) pin_tables: Vec<ptr::NonNull<pins::Pins>>,
    /// Direct-mapped cache of `bindings` (`mirror::lookup`): (address, C object) pairs, each a
    /// current entry of the map or `(0, null)`; `mirror::bindings_insert`/`bindings_remove`
    /// keep it so.
    pub(crate) lookup_cache: [(usize, *mut ffi::PyObject); mirror::LOOKUP_CACHE],
    /// Statically allocated extension instance → index of its companion in `roots`.
    pub(crate) static_instances: AddrMap<usize>,
    /// Every binding whose x2 object a minor collection can free (old objects are live in a
    /// minor): those made since the last collection, and those whose object a minor kept young
    /// (reached only from a dead object with a finalizer; `gc_hooks::sweep_weak`). Each listed
    /// head's `link` is its index here; `mirror::unbind` removes the entry, so every listed
    /// object is bound.
    pub(crate) young: Vec<ptr::NonNull<ffi::PyObject>>,
    /// Extension blocks bound to their companions that are old. They are not in `bindings`
    /// (the companion holds its block): each one sits in `young` until a weak sweep finds its
    /// companion old, then here, its head's `link` being its index in the list it is on
    /// (`mirror::unbind` removes it).
    pub(crate) natives: Vec<ptr::NonNull<ffi::PyObject>>,
    /// Recycled C blocks per size class (`mirror::block_alloc`), freed at teardown.
    pub(crate) free_blocks: [Vec<ptr::NonNull<u8>>; mirror::BLOCK_CLASSES],
    /// Bytes held by `free_blocks` (at most `mirror::BLOCK_CACHE_BYTES`).
    pub(crate) free_bytes: usize,
    /// Unreferenced immediate mirrors kept for the next crossing of the same value
    /// (`mirror::retire_immediate`): (value bits, mirror), `(0, null)` when empty.
    pub(crate) immediates: [(u64, *mut ffi::PyObject); mirror::IMMEDIATE_CACHE],
    /// Unreferenced immediate int (0) and float (1) mirrors whose `immediates` entry was
    /// taken, kept for the next crossing of any value of their kind
    /// (`mirror::retire_immediate`); freed at teardown.
    pub(crate) spare_immediates: [Vec<ptr::NonNull<ffi::PyObject>>; 2],
    /// Freed blocks kept poisoned and out of reuse while poisoning is on
    /// (`mirror::enable_poison`), oldest first; freed at teardown.
    pub(crate) quarantine: std::collections::VecDeque<ptr::NonNull<mirror::MirrorHead>>,
    /// The collector's view of the C objects: tracked blocks and cyclic garbage (ADR 0051).
    pub(crate) cycles: cycles::CycleState,
    /// C objects whose x2 objects died, released at the next service.
    pub(crate) release: Vec<ptr::NonNull<ffi::PyObject>>,
    /// Advanced by every weak sweep (which rebuilds `young`) and in a fork child.
    pub(crate) epoch: u32,
    /// True while the service runs (re-entrant calls return at once).
    pub(crate) servicing: bool,
    /// Ended C buffer exports (`Box<Py_buffer>` addresses) whose `bf_releasebuffer` and
    /// exporter reference wait for the service (`buffer::drain_releases`).
    pub buffer_releases: Vec<*mut core::ffi::c_void>,
    /// C buffer views filled from x2 exporters and not released yet: their exports' roots
    /// are reported to every collection (`buffer::HeldViews`).
    pub(crate) held_views: buffer::HeldViews,
    /// Allocations of released view holds, reused by the next `PyObject_GetBuffer`.
    pub(crate) hold_cache: buffer::HoldCache,
    /// Strong roots reported to the collector: x2 types of static C types, companions of
    /// statically allocated C instances, module-level objects C keeps for the process.
    pub roots: Vec<Value>,
    /// The x2 values of C-only cyclic garbage an explicit collection kept under
    /// `gc.DEBUG_SAVEALL` (`cycles::clear_garbage`), rooted until `gc` takes them
    /// ([`take_saved_garbage`]).
    pub(crate) saved_garbage: Vec<Value>,
    /// Kind operations registered by the owning areas.
    pub(crate) kind_ops: [Option<&'static KindOps>; MirrorKind::COUNT],
    /// The types area's state (type watchers).
    pub(crate) types: crate::types::TypesState,
    /// Forward slot-wrapper definitions, deduplicated by (slot, C function) (W4).
    pub(crate) slot_wrappers: crate::types::slots_fwd::WrapperRegistry,
    /// The type bridge's x2 `Type` → `PyTypeObject*` function (registered by the types area).
    pub type_to_c: Option<TypeToC>,
    /// The types area's `native_size` (registered by its `init`); mirrors are never NATIVE-sized
    /// before it is set.
    pub native_size: Option<NativeSize>,
    /// `PyDict_AddWatcher` callback addresses by watcher id (0 = none); owned by the containers
    /// area.
    pub dict_watchers: [usize; 8],
    /// Tuple mirrors whose items a crossing is filling (containers area; iterative, not
    /// recursive, for nested tuples).
    pub(crate) tuple_fill: crate::tuple::Fill,
    /// Module registry and C audit hooks of the modules area (W6).
    pub(crate) modules: crate::module::ModuleState,
    /// Last-seen registered thread block of this binding and its `ThreadData` companion,
    /// avoiding TLS and cross-crate lookups on every C call (`forget_cached_thread` clears it).
    pub(crate) cached_thread: *mut ThreadState,
    pub(crate) cached_data: *mut ThreadData,
}

impl CapiState {
    fn new() -> Self {
        Self {
            bindings: mirror::BindingMap::default(),
            pin_tables: Vec::new(),
            lookup_cache: [(0, ptr::null_mut()); mirror::LOOKUP_CACHE],
            static_instances: AddrMap::default(),
            young: Vec::new(),
            natives: Vec::new(),
            free_blocks: [const { Vec::new() }; mirror::BLOCK_CLASSES],
            free_bytes: 0,
            immediates: [(0, ptr::null_mut()); mirror::IMMEDIATE_CACHE],
            spare_immediates: [Vec::new(), Vec::new()],
            quarantine: std::collections::VecDeque::new(),
            cycles: cycles::CycleState::default(),
            release: Vec::new(),
            epoch: 0,
            servicing: false,
            buffer_releases: Vec::new(),
            held_views: buffer::HeldViews::default(),
            hold_cache: buffer::HoldCache::default(),
            roots: Vec::new(),
            saved_garbage: Vec::new(),
            kind_ops: [None; MirrorKind::COUNT],
            type_to_c: None,
            native_size: None,
            dict_watchers: [0; 8],
            tuple_fill: crate::tuple::Fill::new(),
            modules: crate::module::ModuleState::new(),
            types: crate::types::TypesState::new(),
            slot_wrappers: crate::types::slots_fwd::WrapperRegistry::default(),
            cached_thread: null_mut(),
            cached_data: null_mut(),
        }
    }
}

/// Binds the C API to `vm` (idempotent for a bound interpreter).
///
/// Registers the `CObject` family, makes the interpreter's binding (ADR 0113: it takes the
/// C API lock and publishes the binding), installs the collector hooks and initialises every
/// area (`docs/contracts/capi.md` §3.2).
pub fn init(vm: &mut VmThread) -> PyResult<()> {
    // C code reads the locale CPython sets at start-up (`setlocale(LC_CTYPE, "")`).
    vm::program::ensure_ctype_locale(vm);
    if BOUND.load(Ordering::Acquire) == vm.interpreter_ptr() {
        return Ok(());
    }
    cobject::register(&mut vm.rt);
    if vm.config().gc_verify || cfg!(debug_assertions) {
        mirror::enable_poison();
    }
    let state = Box::into_raw(Box::new(CapiState::new()));
    let first = binding::create(vm, state);
    vm.rt.set_capi_hooks(&gc_hooks::HOOKS, state.cast());
    cobject::set_trace_hook(Some(cycles::trace_block));
    objects::descr::set_foreign_direct(&cfunction::DIRECT);
    vm.at_teardown(teardown);
    vm.add_thread_exit_hook(thread_exit);
    let rt = &mut vm.rt;
    types::init(rt)?;
    statics::init(rt)?;
    if first {
        alloc::init();
    }
    exceptions::init(rt)?;
    float::init();
    long::init();
    complex::init();
    tuple::init();
    list::init();
    dict::init(rt);
    set::init();
    cell::init();
    slice::init();
    unicode::init();
    bytes::init();
    bytearray::init();
    memoryview::init(rt)?;
    capsule::init(rt)?;
    descr::init(rt)?;
    cfunction::init(rt)?;
    module::init();
    runtime::init(rt)?;
    context::init(rt)?;
    types::init_late(rt)?;
    datetime::init(rt);
    globals::sync_flags(rt);
    if !vm::interpreters::is_main(vm) {
        // Registered last, so it runs before the other teardown hooks.
        vm.at_teardown(finalize_modules);
    }
    Ok(())
}

/// The end of a bound subinterpreter: its C modules' `m_clear` and `m_free` (ADR 0113 §7).
fn finalize_modules(vm: &mut VmThread) {
    if BOUND.load(Ordering::Acquire) == vm.interpreter_ptr() {
        module::finalize_all(&mut vm.rt);
    }
}

/// Unbinds the C API when its interpreter ends. C objects still referenced by extension
/// globals are leaked, as CPython leaks them at finalization.
fn teardown(vm: &mut VmThread) {
    if BOUND.load(Ordering::Acquire) != vm.interpreter_ptr() {
        return;
    }
    vm.rt.clear_capi_hooks();
    if binding::count() == 1 {
        cobject::set_trace_hook(None);
    }
    vm.rt.set_c_sequence_hook(None);
    let state = STATE.load(Ordering::Acquire);
    binding::destroy(vm);
    if !state.is_null() {
        // SAFETY: the state was created by `Box::into_raw` in `init` and nothing refers to it
        // any more (the hooks are cleared and the globals reset).
        let state = unsafe { Box::from_raw(state) };
        for block in state.free_blocks.iter().flatten() {
            // SAFETY: recycled blocks came from the system allocator and are unused.
            unsafe { libc::free(block.as_ptr().cast()) };
        }
        for &(_, op) in &state.immediates {
            if !op.is_null() {
                // SAFETY: a cached immediate mirror, unused; its block starts at its head.
                unsafe { libc::free(mirror::head(op).cast()) };
            }
        }
        for op in state.spare_immediates.iter().flatten() {
            // SAFETY: a spare immediate mirror, unused; its block starts at its head.
            unsafe { libc::free(mirror::head(op.as_ptr()).cast()) };
        }
        for head in &state.quarantine {
            // SAFETY: quarantined blocks came from the system allocator and are unused.
            unsafe { libc::free(head.as_ptr().cast()) };
        }
    }
}

/// The x2 values of the C-only cyclic garbage kept under `gc.DEBUG_SAVEALL`, for `gc.garbage`.
///
/// They are what the explicit collections of the interpreter whose runtime is `rt` kept since
/// the last call (C-only blocks get their companions); empty when the C API is not bound to
/// it. From now on the caller roots them.
pub fn take_saved_garbage(rt: &Rt) -> Vec<Value> {
    if !is_bound(rt) {
        return Vec::new();
    }
    // SAFETY: bound to this interpreter, whose GIL the caller holds.
    core::mem::take(&mut unsafe { state() }.saved_garbage)
}

/// Preserves abandoned C release work in the child, before the VM drops vanished blocks.
///
/// This runs no callbacks. The surviving attachment processes the work with the fresh GIL.
pub fn before_fork_threads_reset(vm: &VmThread) {
    if !is_bound(&vm.rt) {
        return;
    }
    runtime::before_fork_threads_reset();
    let threads = vm.threads();
    let survivor = threads.active();
    let mut thread = threads.head();
    while !thread.is_null() {
        // SAFETY: the child still holds the GIL and all these blocks remain registered.
        unsafe {
            if thread != survivor {
                transfer_thread_work(survivor, thread);
            }
            thread = (*thread).next();
        }
    }
    // SAFETY: this binding is ours; a GIL replacement may restart its switch epoch.
    let state = unsafe { state() };
    state.cached_thread = null_mut();
    state.cached_data = null_mut();
    state.epoch = state.epoch.wrapping_add(1);
}

/// Moves work whose owner will not run again to another block of the same interpreter.
///
/// # Safety
/// The caller holds their GIL; the two blocks are distinct and their companions unborrowed.
unsafe fn transfer_thread_work(recipient: *const ThreadState, source: *const ThreadState) -> bool {
    // SAFETY: caller contract.
    let Some(data) = (unsafe { existing_thread_data(source) }) else {
        return false;
    };
    if data.drain.is_empty() && data.trash.is_empty() {
        return false;
    }
    // SAFETY: caller contract; the two companions are distinct.
    let recipient = unsafe { thread_data_for(recipient) };
    if recipient.drain.is_empty() {
        core::mem::swap(&mut recipient.drain, &mut data.drain);
    } else {
        recipient.drain.append(&mut data.drain);
    }
    if recipient.trash.is_empty() {
        core::mem::swap(&mut recipient.trash, &mut data.trash);
    } else {
        recipient.trash.append(&mut data.trash);
    }
    true
}

/// Rejoins bound GILs to a fresh C API lock and promotes the forking thread's C record.
pub fn after_fork_child(vm: &VmThread) {
    binding::after_fork_child(vm);
    if is_bound(&vm.rt) {
        runtime::after_fork_child(vm);
        // SAFETY: the survivor holds its GIL; the old blocks' queues were transferred here.
        let data = unsafe { existing_thread_data(vm.threads().active()) };
        if data.is_some_and(|data| !(data.drain.is_empty() && data.trash.is_empty())) {
            vm.rt.thread().request_poll(abi::Thread::POLL_WEAKREF);
        }
    }
}

/// A value used only by the thread that holds the GIL, shared by every thread running Python
/// (`docs/design/threads.md` §12.4): the registries that were thread-locals. Each binding of
/// the C API has its own (ADR 0113), built on its first use in that binding (a registry
/// indexes the interpreter's roots) and dropped when the binding ends ([`forget_shared`]).
/// `with` hands out a shared reference; interior mutability (`RefCell`) is the value's.
pub(crate) struct GilShared<T> {
    /// Builds the value.
    init: fn() -> T,
    /// The values by binding id, each from `Box::into_raw` (a value stays put while values of
    /// other bindings are added).
    slots: core::cell::UnsafeCell<Vec<(u64, *mut T)>>,
    /// Whether the value is listed for [`forget_shared`].
    listed: core::sync::atomic::AtomicBool,
}

// SAFETY: only the holder of the C API lock calls `with` and `forget` (exported functions and
// trampolines run under it), so the values are never accessed by two threads at once.
unsafe impl<T> Sync for GilShared<T> {}

impl<T: 'static> GilShared<T> {
    /// A value built by `init` on first use in each binding.
    pub(crate) const fn new(init: fn() -> T) -> Self {
        Self {
            init,
            slots: core::cell::UnsafeCell::new(Vec::new()),
            listed: core::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Runs `f` with the value of the active binding.
    pub(crate) fn with<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        let generation = GENERATION.load(Ordering::Relaxed);
        // SAFETY: only the holder of the C API lock gets here (see the `Sync` impl). The vector
        // grows only when a binding uses the value first; the values themselves are boxed, so
        // a reference an outer `f` holds stays valid.
        let value = unsafe {
            let slots = &mut *self.slots.get();
            if let Some(&(_, value)) = slots.iter().find(|(id, _)| *id == generation) {
                value
            } else {
                let value = Box::into_raw(Box::new((self.init)()));
                slots.push((generation, value));
                value
            }
        };
        if !self.listed.load(Ordering::Relaxed) && !self.listed.swap(true, Ordering::Relaxed) {
            SHARED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(self);
        }
        // SAFETY: a live boxed value; only shared references to it are handed out.
        f(unsafe { &*value })
    }
}

/// A [`GilShared`] whose value of an ended binding can be dropped.
trait Forget {
    /// Drops the value of binding `id`, if any.
    fn forget(&self, id: u64);
}

impl<T> Forget for GilShared<T> {
    fn forget(&self, id: u64) {
        // SAFETY: called by the holder of the C API lock when binding `id` ends, when no `with`
        // of that binding runs.
        let slots = unsafe { &mut *self.slots.get() };
        slots.retain(|&(owner, value)| {
            if owner == id {
                // SAFETY: made by `Box::into_raw` in `with`, no longer reachable.
                drop(unsafe { Box::from_raw(value) });
            }
            owner != id
        });
    }
}

/// The [`GilShared`] values used so far.
static SHARED: std::sync::Mutex<Vec<&'static (dyn Forget + Sync)>> =
    std::sync::Mutex::new(Vec::new());

/// Drops the [`GilShared`] values of binding `id` (it ended).
pub(crate) fn forget_shared(id: u64) {
    let listed = SHARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for shared in listed {
        shared.forget(id);
    }
}

/// The id of the active binding (the key of [`GilShared`] values); 0 when none is active.
static GENERATION: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Publishes a binding's C state, interpreter identity and id, or clears them.
pub(crate) fn publish(state: *mut CapiState, interp: *mut Interpreter, id: u64) {
    STATE.store(state, Ordering::Release);
    BOUND.store(interp, Ordering::Release);
    GENERATION.store(id, Ordering::Relaxed);
}

/// True while a binding is active ([`init`] bound the C API to an interpreter).
pub fn is_initialized() -> bool {
    !STATE.load(Ordering::Acquire).is_null()
}

/// True when [`init`] bound the C API to the interpreter whose runtime is `rt`, called by a
/// thread holding that interpreter's GIL (its binding is then the active one, ADR 0113).
pub fn is_bound(rt: &Rt) -> bool {
    let bound = BOUND.load(Ordering::Acquire);
    !bound.is_null() && rt.interpreter_ptr() == bound.cast()
}

/// Number of x2 objects that currently have a C object (diagnostics and tests); 0 before
/// [`init`].
pub fn binding_count() -> usize {
    let state = STATE.load(Ordering::Acquire);
    if state.is_null() {
        return 0;
    }
    // SAFETY: the state lives from `init` to teardown; listed objects are bound headed
    // objects. Extension blocks are on `natives` or `young`, not in `bindings`.
    unsafe {
        let state = &*state;
        let young_natives = state
            .young
            .iter()
            .filter(|op| Gc::<CObject>::downcast((*mirror::head(op.as_ptr())).value).is_some())
            .count();
        state.bindings.len() + state.natives.len() + young_natives
    }
}

/// The current attachment if it holds the GIL of the active binding.
#[inline]
fn attached_thread() -> *mut ThreadState {
    if !gil::holds_gil() {
        return null_mut();
    }
    let thread = gil::current_thread_state();
    if thread.is_null() {
        return null_mut();
    }
    // SAFETY: the non-null TLS state is registered and belongs to the calling OS thread.
    let interpreter = unsafe { (*(*thread).thread()).interpreter() };
    if interpreter != BOUND.load(Ordering::Acquire).cast() {
        return null_mut();
    }
    thread
}

#[inline]
fn running_thread() -> *mut ThreadState {
    let thread = attached_thread();
    if thread.is_null() {
        if !is_initialized() {
            fatal("the C API is not initialized");
        }
        fatal("the C API was called by a thread that does not hold the binding's GIL");
    }
    thread
}

/// The active attachment of `rt` under the GIL, falling back to [`running_thread`] if unset.
#[inline]
pub(crate) fn active_thread(rt: &Rt) -> *mut ThreadState {
    // SAFETY: the C API runtime is a `VmThread`'s.
    let thread = unsafe { VmThread::from_rt_ref(rt) }.threads().active();
    if thread.is_null() {
        running_thread()
    } else {
        thread
    }
}

/// The binding's runtime pointer, preferring the calling attachment's scoped reborrow.
#[inline]
unsafe fn runtime_ptr() -> *mut Rt {
    let bound = BOUND.load(Ordering::Acquire);
    if bound.is_null() {
        fatal("the C API is not initialized");
    }
    // Keep the historical debug-only check. In release, native libraries also use this
    // accessor from detached sections that only read an already-live object.
    #[cfg(debug_assertions)]
    if !gil::holds_gil() {
        fatal("the C API was called by a thread that does not hold the GIL");
    }

    // SAFETY: `bound` is the active binding's live interpreter.
    let threads = unsafe { (*bound).threads() };
    if !threads.several() {
        let active = threads.active();
        if !active.is_null() {
            let state = STATE.load(Ordering::Relaxed);
            if !state.is_null() {
                // SAFETY: `STATE` was published before `BOUND`; single registered thread in
                // this binding, so `cached_data` stays live while `active` matches.
                unsafe {
                    if (*state).cached_thread == active {
                        let scoped = (*(*state).cached_data).rt;
                        if !scoped.is_null() {
                            return scoped;
                        }
                    }
                }
            }
            // SAFETY: `active` is registered and live.
            return unsafe { (*(*active).thread()).runtime().cast() };
        }
    }

    // SAFETY: forwarded caller contract.
    unsafe { runtime_ptr_slow(bound) }
}

/// Multi-threaded and legacy-detached path of [`runtime_ptr`].
#[cold]
#[inline(never)]
unsafe fn runtime_ptr_slow(bound: *mut Interpreter) -> *mut Rt {
    let thread = gil::current_thread_state();
    if !thread.is_null() {
        // SAFETY: this pthread's TLS block stays registered while it runs or is parked.
        let abi_thread = unsafe { &*(*thread).thread() };
        if abi_thread.interpreter() == bound.cast() {
            // SAFETY: this thread's companion is immutable from other threads while registered.
            let data = unsafe { (*thread).capi_thread_data().cast::<ThreadData>() };
            if !data.is_null() {
                // SAFETY: `data` is live while `thread` is registered.
                let scoped = unsafe { (*data).rt };
                if !scoped.is_null() {
                    return scoped;
                }
            }
            return abi_thread.runtime().cast();
        }
    }

    // Legacy release-mode lookup for a native caller without an attachment to the binding.
    // Use its stable main block, not a transient holder that may leave the registry.
    // SAFETY: the caller keeps the binding and its main block alive for the access.
    unsafe {
        let main = (*bound).threads().main();
        (*(*main).thread()).runtime().cast()
    }
}

/// The runtime of the C API interpreter, for exported functions.
///
/// # Safety
/// The active binding must be live throughout the access. Callers may use runtime state
/// only under its GIL; a detached release-mode accessor may only read an already-live
/// object's data without mutating runtime state. Do not keep the reference across a return
/// to C or use it while an outer borrow is in use (enter a [`CallScope`] before calling C).
pub unsafe fn rt<'a>() -> &'a mut Rt {
    // SAFETY: the caller keeps the binding live and excludes use of a suspended outer borrow.
    unsafe { &mut *runtime_ptr() }
}

/// The C API interpreter as a `VmThread`, for exported functions that need it.
///
/// # Safety
/// As for [`rt`].
pub unsafe fn vm<'a>() -> &'a mut VmThread {
    // SAFETY: rt() selected the running VM's runtime (caller contract of `rt`).
    unsafe { VmThread::from_rt(rt()) }
}

/// The C API state.
///
/// # Safety
/// Called after [`init`] on the interpreter thread; the reference is not kept across calls
/// that may reach C code or the collector's hooks.
pub(crate) unsafe fn state<'a>() -> &'a mut CapiState {
    let state = STATE.load(Ordering::Relaxed);
    if state.is_null() {
        fatal("the C API is not initialized");
    }
    // SAFETY: the state lives from `init` to teardown (caller contract).
    unsafe { &mut *state }
}

/// Appends `value` to the strong roots of the C API (never removed).
///
/// # Safety
/// As for [`rt`].
pub unsafe fn add_root(value: Value) -> usize {
    // SAFETY: forwarded caller contract.
    let state = unsafe { state() };
    state.roots.push(value);
    state.roots.len() - 1
}

/// Prints `Fatal Python error: <message>` and aborts the process (`Py_FatalError`).
pub fn fatal(message: &str) -> ! {
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "Fatal Python error: {message}");
    let _ = stderr.flush();
    std::process::abort()
}

/// Opens a scope for C code that acquired the GIL without a Rust-to-C call.
pub(crate) fn enter_thread_scope() {
    // SAFETY: by the GIL holder, with no other companion access live.
    unsafe { thread_data() }.depth += 1;
}

/// Closes the scope opened by [`enter_thread_scope`] before releasing the GIL.
pub(crate) fn leave_thread_scope() {
    // SAFETY: by the GIL holder, with no other companion access live.
    if unsafe { thread_data() }.depth == 1 {
        // SAFETY: the C caller owns this attachment's runtime.
        let rt = unsafe { rt() };
        gc_hooks::drain(rt);
        gc_hooks::service(rt);
    }
    // SAFETY: as above; the scope is still open.
    unsafe { thread_data() }.depth -= 1;
}

/// Cleans up C data while the exiting block still holds the GIL and is registered.
fn thread_exit(vm: &mut VmThread) {
    if !is_bound(&vm.rt) {
        return;
    }
    gc_hooks::drain(&mut vm.rt);
    forget_cached_thread(vm.threads().active());
    runtime::thread_exit(vm);
}

#[cold]
#[inline(never)]
fn enter_not_bound() -> ! {
    if !is_initialized() {
        fatal("the C API is not initialized");
    }
    fatal("the C API was called by a thread that does not hold the binding's GIL");
}

#[cold]
#[inline(never)]
fn drain_scope_buffers(rt: &mut Rt) {
    // SAFETY: on the interpreter thread with nothing pending; may run C release code.
    unsafe { crate::buffer::drain_releases(rt) };
    if rt.is_pending() {
        rt.report_pending_unraisable(
            Value::NONE,
            "Exception ignored while releasing a C buffer",
        );
    }
}

/// An x2-to-C transition in progress (`docs/contracts/capi.md` §3.4).
///
/// The scoped runtime reborrow is visible only to the attachment making the call. The
/// outermost exit drains immediate mirrors and services pending C releases.
#[must_use = "a scope covers the C call made while it is alive"]
pub struct CallScope {
    rt: *mut Rt,
    thread: *mut ThreadState,
    data: *mut ThreadData,
    previous_rt: *mut Rt,
    mark: CallMark,
}

impl CallScope {
    /// Enters a scope for a C call made by the holder of `rt`.
    #[inline]
    pub fn enter(rt: &mut Rt) -> Self {
        let bound = BOUND.load(Ordering::Acquire);
        if bound.is_null() || rt.interpreter_ptr() != bound.cast() {
            enter_not_bound();
        }
        // SAFETY: scopes are entered by the VM-backed runtime holding the GIL.
        let vm = unsafe { VmThread::from_rt_ref(rt) };
        let active = vm.threads().active();
        let thread = if active.is_null() {
            running_thread()
        } else {
            active
        };
        debug_assert!(
            gil::holds_gil(),
            "the C API was called by a thread that does not hold the binding's GIL"
        );
        debug_assert_eq!(
            gil::current_thread_state(),
            thread,
            "CallScope::enter on non-active thread"
        );
        // Released buffer exports run before the next C call. The queue is taken before
        // entering their own scope, so this does not recurse.
        // SAFETY: this thread holds the binding's GIL.
        if !unsafe { state() }.buffer_releases.is_empty() && !rt.is_pending() {
            drain_scope_buffers(rt);
        }
        // SAFETY: the active state and its companion are disjoint and accessed under the GIL.
        let state = unsafe { state() };
        let data = if state.cached_thread == thread {
            // SAFETY: `cached_data` belongs to the live `thread` block.
            unsafe { &mut *state.cached_data }
        } else {
            // SAFETY: `thread` is live and registered in this binding.
            unsafe { cache_thread_data(state, thread) }
        };
        let companion = ptr::from_mut(&mut *data);
        let previous_rt = data.rt;
        let mark = data.mark;
        data.rt = ptr::from_mut(rt);
        data.depth += 1;
        data.mark = CallMark {
            young: (u64::from(state.epoch) << 32) | state.young.len() as u64,
            // SAFETY: scopes are entered by the VM-backed runtime holding the GIL.
            switches: unsafe { VmThread::from_rt_ref(rt) }.thread_switch_epoch(),
        };
        Self {
            rt: ptr::from_mut(rt),
            thread,
            data: companion,
            previous_rt,
            mark,
        }
    }
}

impl Drop for CallScope {
    #[inline]
    fn drop(&mut self) {
        let bound = BOUND.load(Ordering::Acquire);
        // SAFETY: a non-null `bound` is the active binding's live interpreter.
        let same_attachment = !bound.is_null() && unsafe { (*bound).threads().active() } == self.thread;
        assert!(same_attachment, "C call returned to a different attachment");
        debug_assert!(gil::holds_gil(), "C call returned without the GIL");
        debug_assert_eq!(
            gil::current_thread_state(),
            self.thread,
            "C call returned to a different attachment"
        );
        // SAFETY: the companion `enter` stored; no other companion access is live.
        let data = unsafe { &mut *self.data };
        if data.depth == 1 {
            let needs_drain = !data.drain.is_empty() || !data.trash.is_empty();
            if needs_drain {
                // SAFETY: the scope holds this attachment's exclusive runtime reborrow.
                gc_hooks::drain(unsafe { &mut *self.rt });
            }
            // SAFETY: the state lives under this binding's GIL.
            if gc_hooks::service_due(unsafe { state() }) {
                // SAFETY: as above.
                gc_hooks::service(unsafe { &mut *self.rt });
            }
        }
        // SAFETY: as above; callbacks have exited their own scopes.
        let data = unsafe { &mut *self.data };
        data.depth -= 1;
        data.mark = self.mark;
        data.rt = self.previous_rt;
    }
}
