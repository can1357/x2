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
use std::thread::{self, ThreadId};

use abi::Value;
use objects::{Exc, PyResult, Rt, cobject};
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
    pub(crate) bindings: AddrMap<ptr::NonNull<ffi::PyObject>>,
    /// Statically allocated extension instance → index of its companion in `roots`.
    pub(crate) static_instances: AddrMap<usize>,
    /// Addresses of x2 objects bound since the last collection: every binding whose x2
    /// object a minor collection can free (older objects are live in a minor).
    pub(crate) young: Vec<usize>,
    /// C objects whose x2 objects died, released at the next service.
    pub(crate) release: Vec<ptr::NonNull<ffi::PyObject>>,
    /// Immediate mirrors whose count reached zero, freed when the outermost scope exits.
    pub(crate) drain: Vec<ptr::NonNull<ffi::PyObject>>,
    /// Nesting depth of [`CallScope`]s.
    pub(crate) depth: u32,
    /// True while the service runs (re-entrant calls return at once).
    pub(crate) servicing: bool,
    /// Ended C buffer exports (`Box<Py_buffer>` addresses) whose `bf_releasebuffer` and
    /// exporter reference wait for the service (`buffer::drain_releases`).
    pub buffer_releases: Vec<*mut core::ffi::c_void>,
    /// Strong roots reported to the collector: x2 types of static C types, companions of
    /// statically allocated C instances, module-level objects C keeps for the process.
    pub roots: Vec<Value>,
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
    /// The interpreter thread.
    pub(crate) owner_thread: ThreadId,
}

impl CapiState {
    fn new() -> Self {
        Self {
            bindings: AddrMap::default(),
            static_instances: AddrMap::default(),
            young: Vec::new(),
            release: Vec::new(),
            drain: Vec::new(),
            depth: 0,
            servicing: false,
            buffer_releases: Vec::new(),
            roots: Vec::new(),
            kind_ops: [None; MirrorKind::COUNT],
            type_to_c: None,
            native_size: None,
            dict_watchers: [0; 8],
            tuple_fill: crate::tuple::Fill::new(),
            modules: crate::module::ModuleState::new(),
            types: crate::types::TypesState::new(),
            slot_wrappers: crate::types::slots_fwd::WrapperRegistry::default(),
            owner_thread: thread::current().id(),
        }
    }
}

/// Binds the C API to `vm` (idempotent for the bound interpreter).
///
/// Registers the `CObject` family, installs the collector hooks, publishes the runtime for
/// exported functions and initialises every area (`docs/contracts/capi.md` §3.2). Raises
/// `ImportError` when another interpreter is bound.
pub fn init(vm: &mut VmThread) -> PyResult<()> {
    let vm_ptr = ptr::from_mut(vm);
    let bound = BOUND_VM.load(Ordering::Acquire);
    if bound == vm_ptr {
        return Ok(());
    }
    if !bound.is_null() {
        return Err(vm.rt.raise(
            Exc::ImportError,
            "C extension modules are bound to another interpreter",
        ));
    }
    cobject::register(&mut vm.rt);
    let state = Box::into_raw(Box::new(CapiState::new()));
    STATE.store(state, Ordering::Release);
    RT.store(&raw mut vm.rt, Ordering::Release);
    BOUND_VM.store(vm_ptr, Ordering::Release);
    vm.rt.set_capi_hooks(&gc_hooks::HOOKS, state.cast());
    vm.at_teardown(teardown);
    let rt = &mut vm.rt;
    types::init(rt)?;
    statics::init(rt)?;
    alloc::init();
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
    Ok(())
}

/// Unbinds the C API when its interpreter ends. C objects still referenced by extension
/// globals are leaked, as CPython leaks them at finalization.
fn teardown(vm: &mut VmThread) {
    if BOUND_VM.load(Ordering::Acquire) != ptr::from_mut(vm) {
        return;
    }
    vm.rt.clear_capi_hooks();
    vm.rt.set_c_sequence_hook(None);
    let state = STATE.swap(null_mut(), Ordering::AcqRel);
    RT.store(null_mut(), Ordering::Release);
    BOUND_VM.store(null_mut(), Ordering::Release);
    if !state.is_null() {
        // SAFETY: the state was created by `Box::into_raw` in `init` and nothing refers to it
        // any more (the hooks are cleared and the globals reset).
        drop(unsafe { Box::from_raw(state) });
    }
}

/// True once [`init`] bound the C API to an interpreter.
pub fn is_initialized() -> bool {
    !STATE.load(Ordering::Acquire).is_null()
}

/// Number of x2 objects that currently have a C object (diagnostics and tests); 0 before
/// [`init`].
pub fn binding_count() -> usize {
    let state = STATE.load(Ordering::Acquire);
    if state.is_null() {
        return 0;
    }
    // SAFETY: the state lives from `init` to teardown; only the map's length is read.
    unsafe { (*state).bindings.len() }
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

/// Aborts when the C API is used from a thread other than the interpreter's (T1).
#[cfg(debug_assertions)]
fn check_thread() {
    let state = STATE.load(Ordering::Relaxed);
    if state.is_null() {
        return;
    }
    // SAFETY: the state lives from `init` to teardown; only the thread id is read.
    let owner = unsafe { (*state).owner_thread };
    if thread::current().id() != owner {
        fatal("the C API was called from a thread that is not the interpreter thread");
    }
}

/// An x2-to-C transition in progress (`docs/contracts/capi.md` §3.4).
///
/// Entering publishes the caller's runtime reborrow for the exported functions C calls; the
/// outermost exit frees the drained immediate mirrors and, with no exception pending, runs the
/// service that releases C objects whose x2 objects died.
#[must_use = "a scope covers the C call made while it is alive"]
pub struct CallScope {
    previous: *mut Rt,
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
        let previous = RT.swap(ptr::from_mut(rt), Ordering::Relaxed);
        // SAFETY: scopes are entered only once the C API is initialized, on its thread.
        let state = unsafe { state() };
        state.depth += 1;
        Self { previous }
    }
}

impl Drop for CallScope {
    fn drop(&mut self) {
        // SAFETY: the scope was entered after `init`; the state outlives it.
        if unsafe { state() }.depth == 1 {
            // SAFETY: the published pointer is this scope's reborrow, and its holder does not
            // use its own reference until the scope ends.
            let rt = unsafe { rt() };
            gc_hooks::drain(rt);
            gc_hooks::service(rt);
        }
        // SAFETY: as above.
        let state = unsafe { state() };
        state.depth -= 1;
        RT.store(self.previous, Ordering::Relaxed);
    }
}
