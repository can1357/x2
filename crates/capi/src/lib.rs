//! CPython 3.15 C API for x2 (PLAN-2.md phases 11-12, `docs/contracts/capi.md`).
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
pub mod dict;
pub(crate) mod eval;
pub mod fileobject;
pub mod list;
pub mod mem;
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
use vm::VmThread;

use crate::mirror::{AddrMap, KindOps, MirrorKind, NativeSize, TypeToC};

/// The runtime exported functions use: the interpreter's `Rt`, or the reborrow of the
/// innermost [`CallScope`].
static RT: AtomicPtr<Rt> = AtomicPtr::new(null_mut());

/// The C API state of the bound interpreter.
static STATE: AtomicPtr<CapiState> = AtomicPtr::new(null_mut());

/// The `VmThread` the C API is bound to (identity only: access goes through [`RT`]).
static BOUND_VM: AtomicPtr<VmThread> = AtomicPtr::new(null_mut());

/// Process-wide state of the C API interpreter (`docs/contracts/capi.md` §3.1).
pub struct CapiState {
    /// x2 heap object address → its C object (mirror, extension block, static type).
    pub(crate) bindings: mirror::BindingMap,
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
    /// Immediate mirrors whose count reached zero, freed when the outermost scope exits: the
    /// list of the thread `scopes_owner` (each thread drains only the mirrors its own C code
    /// may still borrow; [`sync_scopes`]).
    pub(crate) drain: Vec<ptr::NonNull<ffi::PyObject>>,
    /// Nesting of `_Py_Dealloc` calls in progress (`refcnt`'s trashcan).
    pub(crate) dealloc_depth: u32,
    /// Deallocations deferred by the trashcan, run by the outermost `_Py_Dealloc`.
    pub(crate) trash: Vec<ptr::NonNull<ffi::PyObject>>,
    /// Nesting depth of [`CallScope`]s of the thread `scopes_owner`.
    pub(crate) depth: u32,
    /// Advanced by every weak sweep (which empties or rebuilds `young`) and every switch of
    /// `scopes_owner`: a `call_mark` taken under another epoch says nothing.
    pub(crate) epoch: u32,
    /// `epoch << 32 | young.len()` when the innermost [`CallScope`] was entered: the young
    /// entries at or past that index were bound during its C call
    /// (`mirror::steal_result`); `u64::MAX` outside every scope.
    pub(crate) call_mark: u64,
    /// Address of the vm thread state whose depth and drain list are `depth` and `drain`.
    scopes_owner: usize,
    /// The depth and drain list of the other threads that are inside C or have mirrors to
    /// drain, by vm thread state address.
    parked_scopes: AddrMap<(u32, Vec<ptr::NonNull<ffi::PyObject>>)>,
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
}

impl CapiState {
    fn new() -> Self {
        Self {
            bindings: mirror::BindingMap::default(),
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
            drain: Vec::new(),
            depth: 0,
            epoch: 0,
            call_mark: u64::MAX,
            scopes_owner: 0,
            dealloc_depth: 0,
            trash: Vec::new(),
            parked_scopes: AddrMap::default(),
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
        }
    }
}

/// Binds the C API to `vm` (idempotent for a bound interpreter).
///
/// Registers the `CObject` family, makes the interpreter's binding (ADR 0113: it takes the
/// C API lock and publishes the runtime for exported functions), installs the collector hooks
/// and initialises every area (`docs/contracts/capi.md` §3.2).
pub fn init(vm: &mut VmThread) -> PyResult<()> {
    if BOUND_VM.load(Ordering::Acquire) == ptr::from_mut(vm) {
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
    if BOUND_VM.load(Ordering::Acquire) == ptr::from_mut(vm) {
        module::finalize_all(&mut vm.rt);
    }
}

/// Unbinds the C API when its interpreter ends. C objects still referenced by extension
/// globals are leaked, as CPython leaks them at finalization.
fn teardown(vm: &mut VmThread) {
    if BOUND_VM.load(Ordering::Acquire) != ptr::from_mut(vm) {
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

/// The child side of `fork()` after the interpreter replaced its GIL: the bound interpreters'
/// GILs join a fresh C API lock held by the forking thread (ADR 0113).
pub fn after_fork_child(vm: &VmThread) {
    binding::after_fork_child(vm);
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

/// Publishes a binding's globals (ADR 0113): its state, its interpreter (whose runtime
/// exported functions use) and its id; null pointers for none.
pub(crate) fn publish(state: *mut CapiState, vm: *mut VmThread, id: u64) {
    STATE.store(state, Ordering::Release);
    BOUND_VM.store(vm, Ordering::Release);
    let rt = if vm.is_null() {
        null_mut()
    } else {
        // SAFETY: a bound interpreter is live while it is published.
        unsafe { &raw mut (*vm).rt }
    };
    RT.store(rt, Ordering::Release);
    GENERATION.store(id, Ordering::Relaxed);
}

/// The interpreter of the active binding (null when none): readable by threads that do not
/// hold the GIL.
pub(crate) fn bound_vm() -> *mut VmThread {
    BOUND_VM.load(Ordering::Acquire)
}

/// True while a binding is active ([`init`] bound the C API to an interpreter).
pub fn is_initialized() -> bool {
    !STATE.load(Ordering::Acquire).is_null()
}

/// True when [`init`] bound the C API to the interpreter whose runtime is `rt`, called by a
/// thread holding that interpreter's GIL (its binding is then the active one, ADR 0113).
pub fn is_bound(rt: &Rt) -> bool {
    let bound = BOUND_VM.load(Ordering::Acquire);
    !bound.is_null() && ptr::from_ref(rt).cast::<VmThread>() == bound.cast_const()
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

/// The runtime of the C API interpreter, for exported functions.
///
/// # Safety
/// Called on the interpreter thread after [`init`], and the reference is not kept across a
/// return to the C caller or used while an outer `&mut Rt` is in use (the caller entered a
/// [`CallScope`] before calling C).
pub unsafe fn rt<'a>() -> &'a mut Rt {
    let rt = RT.load(Ordering::Relaxed);
    if rt.is_null() {
        fatal("the C API is not initialized");
    }
    #[cfg(debug_assertions)]
    check_thread();
    // SAFETY: the pointer is the bound runtime or the reborrow of the innermost scope
    // (caller contract).
    unsafe { &mut *rt }
}

/// The C API interpreter as a `VmThread`, for exported functions that need it.
///
/// # Safety
/// As for [`rt`].
pub unsafe fn vm<'a>() -> &'a mut VmThread {
    // SAFETY: the runtime is the first field of the bound VmThread (caller contract of `rt`).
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

/// Aborts when the C API is used by a thread that does not hold the GIL.
#[cfg(debug_assertions)]
fn check_thread() {
    if !runtime::holds_gil_here() {
        fatal("the C API was called by a thread that does not hold the GIL");
    }
}

/// Makes the depth and drain list of the thread running Python now the live ones in `state`
/// (`docs/design/threads.md` §12.3): each thread has its own, swapped in by the first scope or
/// service after a hand-off.
#[inline]
pub(crate) fn sync_scopes(state: &mut CapiState, rt: &mut Rt) {
    // SAFETY: the C API's runtime is the first field of its interpreter.
    let running = unsafe { VmThread::from_rt(rt) }.threads().active().addr();
    if running != state.scopes_owner {
        switch_scopes(state, running);
    }
}

/// Parks the live depth and drain list under their thread and installs `running`'s.
#[cold]
fn switch_scopes(state: &mut CapiState, running: usize) {
    state.epoch = state.epoch.wrapping_add(1);
    let depth = core::mem::take(&mut state.depth);
    let drain = core::mem::take(&mut state.drain);
    if depth != 0 || !drain.is_empty() {
        state
            .parked_scopes
            .insert(state.scopes_owner, (depth, drain));
    }
    let (depth, drain) = state.parked_scopes.remove(&running).unwrap_or_default();
    state.depth = depth;
    state.drain = drain;
    state.scopes_owner = running;
}

/// Opens a scope for C code that runs Python from a thread x2 did not enter C on
/// (`PyGILState_Ensure` taking the GIL): mirrors that code borrows are not drained under it.
pub(crate) fn enter_thread_scope() {
    // SAFETY: after init, by the GIL holder; the published runtime is the interpreter's.
    let (state, rt) = unsafe { (state(), rt()) };
    sync_scopes(state, rt);
    state.depth += 1;
}

/// Closes the scope [`enter_thread_scope`] opened (before the GIL is released): the outermost
/// one drains and services as a [`CallScope`] does.
pub(crate) fn leave_thread_scope() {
    // SAFETY: as in `enter_thread_scope`.
    let (state, rt) = unsafe { (state(), rt()) };
    sync_scopes(state, rt);
    if state.depth == 1 {
        gc_hooks::drain(rt);
        gc_hooks::service(rt);
    }
    // SAFETY: as above.
    let state = unsafe { self::state() };
    state.depth = state.depth.saturating_sub(1);
}

/// The end of a thread that ran Python (a thread exit hook, under the GIL): frees the
/// immediate mirrors it left to drain and its C thread state.
fn thread_exit(vm: &mut VmThread) {
    if !is_initialized() {
        return;
    }
    // SAFETY: after init, by the GIL holder.
    let state = unsafe { state() };
    sync_scopes(state, &mut vm.rt);
    gc_hooks::drain(&mut vm.rt);
    // SAFETY: as above.
    let state = unsafe { self::state() };
    state.depth = 0;
    state.drain.clear();
    runtime::thread_exit();
}

/// An x2-to-C transition in progress (`docs/contracts/capi.md` §3.4).
///
/// Entering publishes the caller's runtime reborrow for the exported functions C calls; the
/// outermost exit frees the drained immediate mirrors and, with no exception pending, runs the
/// service that releases C objects whose x2 objects died.
#[must_use = "a scope covers the C call made while it is alive"]
pub struct CallScope {
    previous: *mut Rt,
    /// The enclosing scope's `CapiState::call_mark`, restored on exit.
    mark: u64,
}

impl CallScope {
    /// Enters a scope for a C call made by the holder of `rt`.
    pub fn enter(rt: &mut Rt) -> Self {
        // A released C buffer export's `bf_releasebuffer` runs before the next C call, as in
        // CPython (the queue is taken before its own scope is entered, so this does not recurse).
        // SAFETY: scopes are entered only once the C API is initialized, on its thread.
        if !unsafe { state() }.buffer_releases.is_empty() && !rt.is_pending() {
            // SAFETY: on the interpreter thread with nothing pending; may run C release code.
            unsafe { crate::buffer::drain_releases(rt) };
            if rt.is_pending() {
                rt.report_pending_unraisable(
                    Value::NONE,
                    "Exception ignored while releasing a C buffer",
                );
            }
        }
        // Only the holder of the GIL writes `RT`: a load and a store, not a locked swap.
        let previous = RT.load(Ordering::Relaxed);
        RT.store(ptr::from_mut(rt), Ordering::Relaxed);
        // SAFETY: scopes are entered only once the C API is initialized, by the GIL holder.
        let state = unsafe { state() };
        sync_scopes(state, rt);
        state.depth += 1;
        let mark = state.call_mark;
        state.call_mark = (u64::from(state.epoch) << 32) | state.young.len() as u64;
        Self { previous, mark }
    }
}

impl Drop for CallScope {
    fn drop(&mut self) {
        // SAFETY: the scope was entered after `init`; the state outlives it; the published
        // runtime is the interpreter's.
        unsafe { sync_scopes(state(), rt()) };
        // SAFETY: as above.
        if unsafe { state() }.depth == 1 {
            // SAFETY: the published pointer is this scope's reborrow, and its holder does not
            // use its own reference until the scope ends.
            let rt = unsafe { rt() };
            // SAFETY: as above.
            if !unsafe { state() }.drain.is_empty() {
                gc_hooks::drain(rt);
            }
            // SAFETY: as above.
            if gc_hooks::service_due(unsafe { state() }) {
                gc_hooks::service(rt);
            }
        }
        // SAFETY: as above.
        let state = unsafe { state() };
        state.depth -= 1;
        state.call_mark = self.mark;
        RT.store(self.previous, Ordering::Relaxed);
    }
}
