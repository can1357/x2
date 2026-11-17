//! [`VmThread`]: the per-thread interpreter state, its start-up (objects-api §2.2), its GC
//! roots, the handled-exception stack and the call hook.
//!
//! **One pointer.** `VmThread` is `#[repr(C)]` with the runtime [`Rt`] first, and `Rt` has
//! the [`abi::Thread`] first, so the `*mut Thread` every handler and slow path receives is
//! also a `*mut Rt` and a `*mut VmThread`: [`VmThread::from_thread`] and `Rt::from_thread`
//! are casts. A slow path takes one of the two, never both at once.
//!
//! **Never moves.** [`VmThread::new`] returns it boxed; the heap's root source and the
//! handled-exception stack point into it, and the value stack's frames point into the
//! stack region it owns.
//!
//! **What lives here and nowhere else.** Interpreter state between instructions is
//! `(pc, BASE)`, the frame slots and the heap (D7). This struct holds what is per thread
//! rather than per frame: the driver choice and test modes, the dispatch table the threaded
//! handlers jump through (D6), the handled-exception stack (codegen.md §1.2), the builtins
//! and module tables, the runtime objects the compiler's intrinsics and `LOAD_COMMON_CONST`
//! name, the pending asynchronous exception and signal hook that `poll!` services,
//! the counter for function version tags, the `sys.set_asyncgen_hooks` pair and the
//! per-thread registries of types and native-module state ([`crate::registry`]) and the
//! exit hooks.

use core::cell::Cell;
use core::fmt;
use core::mem::{offset_of, replace};
use core::ptr::{self, NonNull, null, null_mut};
use std::collections::BTreeMap;
use std::error::Error;
use std::io::{self, Write};
use std::thread;

use abi::{CommonConst, Entry, FRAME_HEADER_SLOTS, GcHeader, Kind, Thread, Value};
use compiler::{CodeUnit, Intrinsic};
use gc::{HeapConfig, HeapError, HeapStats, Liveness, RootSource, Roots};
use objects::dict::{self, Dict};
use objects::slots::{self, Change};
use objects::tuple;
use objects::{
    BuiltinType, Exc, Gc, Hooks, MethodDef, PyResult, Raised, Rt, RtConfig, Type, call, descr,
    finalize, intern,
};

use crate::call::call_python;
use crate::code::{self, Code};
use crate::dispatch::{
    COUNT, COUNTING, DEOPT, PLAIN, RECORD, RECORDING, STEPPING, STRESS, THREADED, TRACING,
    match_key,
};
use crate::frame;
use crate::hot::{DEFAULT_HOT_FUNC, DEFAULT_HOT_LOOP, HotState};
use crate::jit_api::JitEngine;
use crate::native::NativeModule;
use crate::quicken::CacheStats;
use crate::registry::{StateKey, TypeKey};
use crate::stack::{STACK_BYTES, StackRegion};
use crate::{cell, function, generator, import, module, traceback};

/// Which driver runs bytecode (D1).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Driver {
    /// One `extern "rust-preserve-none"` handler per opcode, chained with `become`.
    #[default]
    Threaded,
    /// The `loop { match }` driver: the oracle and the debugger-friendly one.
    Match,
}

/// Inline-cache quickening mode (Phase 6; stored now so the flags exist from the start).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Quicken {
    /// Quicken hot sites.
    #[default]
    On,
    /// `--no-quicken`: run canonical opcodes only.
    Off,
    /// `--deopt-stress`: quicken, and make guards fail at random.
    DeoptStress,
}

/// `--deopt-stress`'s seed when `--deopt-seed` is not given.
pub const DEFAULT_DEOPT_SEED: u64 = 0x5eed;

/// `--jit-hotloop` default: taken back edges of a loop header before the JIT records it
/// (LuaJIT's `hotloop`).
pub const DEFAULT_JIT_HOTLOOP: u16 = 56;
/// `--jit-maxmcode` default: bytes of machine code one thread's JIT may hold (32 MiB).
pub const DEFAULT_JIT_MAXMCODE: usize = 32 << 20;
/// [`VmConfig::jit_dump`] bit: print each trace's IR (`--jit-dump=ir`).
pub const JIT_DUMP_IR: u8 = 1;
/// [`VmConfig::jit_dump`] bit: print each trace's machine code (`--jit-dump=mcode`).
pub const JIT_DUMP_MCODE: u8 = 2;
/// [`VmConfig::jit_dump`] bit: print trace events (start, abort, install, exit, flush;
/// `--jit-dump=trace`).
pub const JIT_DUMP_TRACE: u8 = 4;

/// Where `--record` writes the recorder's text (docs/contracts/jit.md §5).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Record {
    /// No recording.
    #[default]
    Off,
    /// `--record`: standard error, one trace at a time.
    Stderr,
    /// `--record=FILE`: the file [`VmThread::set_record_file`] opened (the command line
    /// calls it right after start-up); nothing is written before it is set.
    File,
    /// In memory, for tests: [`VmThread::take_recording`].
    Buffer,
}

/// Start-up settings of one interpreter thread.
#[derive(Clone, Copy, Debug)]
pub struct VmConfig {
    /// `--driver=match|threaded`.
    pub driver: Driver,
    /// `--step-reenter`: leave and re-enter the driver after every instruction (D6, §2.10).
    pub step_reenter: bool,
    /// `--gc-stress`: collect at every allocation.
    pub gc_stress: bool,
    /// `--gc-verify`: verify the heap around every collection step (gc.md (e)); panics on
    /// the first error.
    pub gc_verify: bool,
    /// `--no-quicken` / `--deopt-stress`.
    pub quicken: Quicken,
    /// `--deopt-seed=N`: the seed of `--deopt-stress`'s generator.
    pub deopt_seed: u64,
    /// `--cache-stats`: count specialisations, misses and quickened executions, and print
    /// the report at exit.
    pub cache_stats: bool,
    /// `--gc-stats`: print the collector's `gc-stats` line at exit.
    pub gc_stats: bool,
    /// False under `--no-hot`: hot counters still run but never trip ([`crate::hot`]).
    pub hot: bool,
    /// `--hot-loop=N`: taken back edges of one loop header per trip (at least 1).
    pub hot_loop: u16,
    /// `--hot-func=N`: entries of one code object per trip (at least 1).
    pub hot_func: u16,
    /// `--record[=FILE]`: record one trace per hot loop ([`crate::record`]).
    pub record: Record,
    /// `--jit=on|off`: whether the command line registers a JIT engine
    /// ([`crate::jit_api`]); off by default.
    pub jit: bool,
    /// `--jit-stress`: hot thresholds of 2, and the engine refuses entries and takes guards
    /// at random (implies `jit`).
    pub jit_stress: bool,
    /// `--jit-dump=ir,mcode,trace`: [`JIT_DUMP_IR`] | [`JIT_DUMP_MCODE`] | [`JIT_DUMP_TRACE`].
    pub jit_dump: u8,
    /// `--jit-hotloop=N`: taken back edges of one loop header before the JIT records it
    /// (with `jit`; replaces `hot_loop`).
    pub jit_hotloop: u16,
    /// `--jit-maxmcode=N` (MiB on the command line): the machine-code limit in bytes.
    pub jit_maxmcode: usize,
    /// Whether the JIT times trace runs and recordings with the real clock (its profitability
    /// and record-time rules); tests turn it off so their outcomes do not depend on load.
    pub jit_timing: bool,
    /// `PYTHONHASHSEED`; `None` picks a random `str`/`bytes` hash key.
    pub hash_seed: Option<u64>,
    /// Nested-driver limit (`sys.setrecursionlimit`).
    pub recursion_limit: u32,
    /// Native stack Rust recursion may use before raising `RecursionError`.
    pub native_stack_bytes: usize,
    /// Usable bytes of the value stack.
    pub stack_bytes: usize,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            driver: Driver::default(),
            step_reenter: false,
            gc_stress: false,
            gc_verify: false,
            quicken: Quicken::default(),
            deopt_seed: DEFAULT_DEOPT_SEED,
            cache_stats: false,
            gc_stats: false,
            hot: true,
            hot_loop: DEFAULT_HOT_LOOP,
            hot_func: DEFAULT_HOT_FUNC,
            record: Record::Off,
            jit: false,
            jit_stress: false,
            jit_dump: 0,
            jit_hotloop: DEFAULT_JIT_HOTLOOP,
            jit_maxmcode: DEFAULT_JIT_MAXMCODE,
            jit_timing: true,
            hash_seed: None,
            recursion_limit: Thread::DEFAULT_RECURSION_LIMIT,
            native_stack_bytes: RtConfig::default().native_stack_bytes,
            stack_bytes: STACK_BYTES,
        }
    }
}

/// Why an interpreter thread could not start.
#[derive(Debug)]
pub enum StartError {
    /// The value stack could not be mapped.
    Stack(io::Error),
    /// The heap could not be created.
    Heap(HeapError),
    /// Bootstrapping the builtin types raised; the exception class's name.
    Bootstrap(String),
    /// `--record` was asked of a binary built without hot counters (`--cfg x2_no_hot`).
    NoHotCounters,
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stack(error) => write!(f, "cannot map the value stack: {error}"),
            Self::Heap(error) => write!(f, "cannot create the heap: {error}"),
            Self::Bootstrap(exception) => write!(f, "bootstrap raised {exception}"),
            Self::NoHotCounters => f.write_str(
                "--record needs hot counters, but this x2 was built without them \
                 (--cfg x2_no_hot); use a default build",
            ),
        }
    }
}

impl Error for StartError {}

/// One entry of the handled-exception stack (CPython's `exc_info` chain, codegen.md §1.2).
///
/// The thread owns the bottom entry; every running generator, coroutine and async generator
/// owns one inside its object and links it on top while it runs. `sys.exception()` is the
/// first non-`None` value from the top down; `EXC_ENTER`/`EXC_LEAVE` change the top value.
/// Entries never move: the thread state is boxed and heap objects stay put.
#[repr(C)]
#[derive(Debug)]
pub struct ExcEntry {
    /// The handled exception, or `None`.
    value: Cell<Value>,
    /// The entry below, null at the bottom or while unlinked.
    previous: Cell<*const Self>,
    /// The heap object holding this entry (for the write barrier), null for the thread's.
    owner: Cell<*mut GcHeader>,
}

impl ExcEntry {
    /// The current value.
    #[inline]
    pub const fn value(&self) -> Value {
        self.value.get()
    }

    /// Stores `value`, behind the write barrier when the entry lives in a heap object (G3).
    #[inline]
    pub fn set(&self, rt: &Rt, value: Value) {
        if let Some(owner) = NonNull::new(self.owner.get()) {
            rt.barrier_object(owner);
        }
        self.value.set(value);
    }

    /// Makes `owner` the object this entry lives in; called once when the object is built.
    pub fn set_owner(&self, owner: NonNull<GcHeader>) {
        self.owner.set(owner.as_ptr());
    }

    /// Drops the reference to the handled exception without a barrier (no edge is created).
    pub fn clear(&self) {
        self.value.set(Value::NONE);
    }
}

/// Runs Python-level signal handlers when a signal arrived ([`VmThread::set_signal_hook`]).
pub type SignalHook = fn(&mut VmThread) -> PyResult<()>;

/// Runs the audit hooks for an event: `(vm, event, args)` ([`VmThread::audit`]).
pub type AuditHook = fn(&mut VmThread, &str, &[Value]) -> PyResult<()>;

/// Issues a warning: `(vm, category, message, stacklevel)` ([`VmThread::warn`]).
pub type WarningHook = fn(&mut VmThread, Value, &str, usize) -> PyResult<()>;

/// Issues a warning with a source object: `(vm, category, message, stacklevel, source)`
/// ([`VmThread::warn_with_source`]).
pub type SourcedWarningHook = fn(&mut VmThread, Value, &str, usize, Value) -> PyResult<()>;

/// Receives the statistics after automatic collections ([`VmThread::set_collection_hook`]).
pub type CollectionHook = fn(&mut VmThread, &HeapStats);

/// Runs once when the program ends ([`VmThread::at_exit`]).
pub type ExitHook = fn(&mut VmThread);

/// Native-only cleanup run when the thread is dropped ([`VmThread::at_teardown`]).
pub type TeardownHook = fn(&mut VmThread);

/// Number of compiler intrinsics ([`compiler::Intrinsic`]).
const INTRINSICS: usize = 10;
/// Number of `LOAD_COMMON_CONST` ids ([`abi::CommonConst`]).
const COMMON_CONSTS: usize = 5;

/// The per-thread interpreter state; see the module docs.
#[repr(C)]
pub struct VmThread {
    /// The runtime; its `th` is the thread state handlers see. First field.
    pub rt: Rt,
    /// The table threaded handlers dispatch through. A copy, so hooks rewrite it in place
    /// (D6, LuaJIT's `lj_dispatch_update`).
    table: [Entry; 256],
    /// The `run_match` instantiation the `match` driver should run
    /// ([`crate::dispatch::match_key`]), kept in step with `table` by
    /// [`Self::refresh_dispatch`].
    match_key: u8,
    /// Start-up settings.
    config: VmConfig,
    /// `sys.settrace`/`sys.setprofile`/`sys.monitoring` state ([`crate::trace`]).
    pub(crate) trace: crate::trace::TraceState,
    /// Hot-counter trips and the `--record` recorder ([`crate::hot`]).
    pub(crate) hot: HotState,
    /// Makes the next code materialisation fail with `MemoryError`
    /// ([`Self::fail_next_materialisation`]).
    fail_materialise: bool,
    /// The registered JIT engine ([`Self::set_jit_engine`]): a box owned by this thread,
    /// held as a raw pointer so the engine can be re-entered ([`crate::jit_api`]).
    jit: Option<NonNull<dyn JitEngine>>,
    /// Nested activations running while the JIT engine's recording is suspended
    /// ([`Self::suspend_jit_recording`]).
    recording_suspended: u32,
    /// True while the `match` driver steps one instruction for a JIT trace (`CALLG`,
    /// `dispatch::x2_jit_step`): anchors then run their saved instruction, as the threaded
    /// `STEPPING` table does, instead of entering a trace natively nested.
    pub(crate) jit_stepping: bool,
    /// Top of the handled-exception stack.
    exc_top: Cell<*const ExcEntry>,
    /// The thread's own bottom entry.
    exc_bottom: ExcEntry,
    /// The interpreter's `builtins` dict (set by the builtins crate), or `None`.
    builtins: Value,
    /// `sys.modules` (set by the import system), or `None`.
    modules: Value,
    /// The canonical `sys` module, whatever Python code does to `sys.modules['sys']`.
    sys_module: Value,
    /// Objects for `Constant::Intrinsic`, `UNBOUND` until installed.
    intrinsics: [Value; INTRINSICS],
    /// Objects for `LOAD_COMMON_CONST`, `UNBOUND` until installed.
    common: [Value; COMMON_CONSTS],
    /// Exception to raise at the next poll, or `None`.
    async_exc: Value,
    /// Runs Python signal handlers at a poll.
    signal_hook: Option<SignalHook>,
    /// The warnings machinery ([`Self::warn`]).
    warning_hook: Option<WarningHook>,
    /// The warnings machinery for warnings with a source ([`Self::warn_with_source`]).
    sourced_warning_hook: Option<SourcedWarningHook>,
    /// The audit machinery ([`Self::audit`]).
    audit_hook: Option<AuditHook>,
    /// `gc.callbacks` delivery ([`Self::set_collection_hook`]).
    collection_hook: Option<CollectionHook>,
    /// The statistics the last delivery (or the hook's installation) saw.
    collection_baseline: HeapStats,
    /// The latest recorded collection not delivered yet.
    collection_pending: Option<HeapStats>,
    /// True while collections are not recorded ([`Self::suppress_collection_notifications`]).
    collections_suppressed: bool,
    /// True while [`Self::service_collector_queues`] runs.
    servicing_queues: bool,
    /// Flushes `sys.stdout`/`sys.stderr` at CPython's flush points ([`Self::set_flush_hook`]).
    flush_hook: Option<ExitHook>,
    /// The innermost driver's native-stack floor ([`Self::driver_native_sp`]); null outside
    /// any driver.
    driver_native_sp: *const u8,
    /// Next `Function.version`; 0 once exhausted.
    next_function_version: u32,
    /// The exception instance the unwinder last chained and recorded a traceback entry for,
    /// so propagating it into further frames adds entries without re-chaining; `None` once
    /// a handler took it.
    last_annotated: Value,
    /// `sys.get_asyncgen_hooks()`: the first-iteration hook, `None` when unset.
    asyncgen_firstiter: Value,
    /// `sys.get_asyncgen_hooks()`: the finalizer hook, `None` when unset.
    asyncgen_finalizer: Value,
    /// Registered types by [`TypeKey`] slot; `NONE` where this thread registered nothing.
    types: Vec<Value>,
    /// Native-module state by [`StateKey`] slot; `UNBOUND` where never set.
    states: Vec<Value>,
    /// Exit hooks in registration order ([`Self::at_exit`]).
    exit_hooks: Vec<ExitHook>,
    /// Teardown hooks in registration order ([`Self::at_teardown`]).
    teardown_hooks: Vec<TeardownHook>,
    /// Set once the exit hooks have run ([`Self::is_finalizing`]).
    finalizing: bool,
    /// Native-module initialisers by module name (Rust only; holds no GC values).
    native_modules: BTreeMap<&'static str, NativeModule>,
    /// `--deopt-stress`'s xorshift state (never 0).
    deopt_rng: u64,
    /// `--cache-stats` counters.
    cache_stats: Option<Box<CacheStats>>,
    /// The collector's view of this state.
    roots: VmRoots,
    /// The value stack mapping (dropped after the heap).
    stack: StackRegion,
}

const _: () = assert!(
    offset_of!(VmThread, rt) == 0,
    "Rt must be the first field of VmThread"
);

impl VmThread {
    /// Creates an interpreter thread: maps the value stack, creates the runtime with the call
    /// hook, installs the root source, bootstraps the builtin types and registers the
    /// interpreter's own object families (objects-api §2.2).
    ///
    /// Builtin functions, modules and the method tables of the runtime types are installed
    /// afterwards by the builtins crate ([`Self::install_methods`], [`Self::set_builtins`]).
    pub fn new(config: VmConfig) -> Result<Box<Self>, StartError> {
        if !crate::hot::COUNTERS && config.record != Record::Off {
            return Err(StartError::NoHotCounters);
        }
        let stack = StackRegion::reserve(config.stack_bytes).map_err(StartError::Stack)?;
        let mut th = Thread::new(stack.start(), stack.end());
        // The bottom frame is a sentinel: four zero header words (floats to the scanner) and
        // no function, so its top is its base and the first real frame goes right above it.
        // SAFETY: the region holds far more than four slots.
        th.base = unsafe { stack.start().add(FRAME_HEADER_SLOTS) };
        th.high_water = th.base;
        th.recursion_limit = config.recursion_limit;
        let rt_config = RtConfig {
            heap: HeapConfig {
                stress: config.gc_stress,
                verify: config.gc_verify,
                ..HeapConfig::default()
            },
            native_stack_bytes: config.native_stack_bytes,
            hash_seed: config.hash_seed,
        };
        let rt = Rt::new(th, rt_config, Hooks { call: call_hook }).map_err(StartError::Heap)?;
        let mut vm = Box::new(Self {
            rt,
            table: THREADED,
            match_key: match_key(false, PLAIN),
            trace: crate::trace::TraceState::new(),
            hot: HotState::new(&config),
            fail_materialise: false,
            jit: None,
            recording_suspended: 0,
            jit_stepping: false,
            deopt_rng: config.deopt_seed | 1,
            cache_stats: config.cache_stats.then(Box::default),
            config,
            exc_top: Cell::new(null()),
            exc_bottom: ExcEntry {
                value: Cell::new(Value::NONE),
                previous: Cell::new(null()),
                owner: Cell::new(null_mut()),
            },
            builtins: Value::NONE,
            modules: Value::NONE,
            sys_module: Value::NONE,
            intrinsics: [Value::UNBOUND; INTRINSICS],
            common: [Value::UNBOUND; COMMON_CONSTS],
            async_exc: Value::NONE,
            signal_hook: None,
            warning_hook: None,
            sourced_warning_hook: None,
            audit_hook: None,
            collection_hook: None,
            collection_baseline: HeapStats::default(),
            collection_pending: None,
            collections_suppressed: false,
            servicing_queues: false,
            flush_hook: None,
            driver_native_sp: null(),
            next_function_version: 1,
            last_annotated: Value::NONE,
            asyncgen_firstiter: Value::NONE,
            asyncgen_finalizer: Value::NONE,
            types: Vec::new(),
            states: Vec::new(),
            exit_hooks: Vec::new(),
            teardown_hooks: Vec::new(),
            finalizing: false,
            native_modules: BTreeMap::new(),
            roots: VmRoots { vm: null_mut() },
            stack,
        });
        vm.refresh_dispatch();
        let raw: *mut Self = &raw mut *vm;
        vm.roots.vm = raw;
        vm.exc_top.set(&raw const vm.exc_bottom);
        let source: NonNull<dyn RootSource> = NonNull::from(&mut vm.roots);
        // SAFETY: `roots` lives inside the boxed state, which never moves; `Drop` removes the
        // source before anything it reaches is freed.
        unsafe { vm.rt.heap_mut().set_root_source(Some(source)) };
        vm.rt
            .bootstrap()
            .map_err(|_| StartError::Bootstrap(pending_name(&vm.rt)))?;
        vm.init_runtime_types()
            .map_err(|_| StartError::Bootstrap(pending_name(&vm.rt)))?;
        Ok(vm)
    }

    /// Registers the interpreter's object families, creates the `traceback` and `frame`
    /// types and sets the defaults of the intrinsic and common-constant tables. Runs after
    /// bootstrap, before any object of these families exists.
    fn init_runtime_types(&mut self) -> PyResult<()> {
        code::init(&mut self.rt);
        function::init(&mut self.rt);
        cell::init(&mut self.rt);
        module::init(&mut self.rt);
        generator::init(&mut self.rt);
        let stop_async = self.rt.ty(BuiltinType::StopAsyncIteration).value(&self.rt);
        self.set_intrinsic(Intrinsic::StopAsyncIteration, stop_async);
        for (id, builtin) in [
            (CommonConst::AssertionError, BuiltinType::AssertionError),
            (
                CommonConst::NotImplementedError,
                BuiltinType::NotImplementedError,
            ),
            (CommonConst::Tuple, BuiltinType::Tuple),
        ] {
            let ty = self.rt.ty(builtin).value(&self.rt);
            self.set_common_const(id, ty);
        }
        self.rt.set_import_hook(import_hook);
        self.rt.set_unraisable_hook(unraisable_hook);
        self.rt.set_generator_next_hook(generator_next_hook);
        traceback::init(self)
    }

    /// The interpreter state a thread pointer belongs to.
    ///
    /// # Safety
    /// `th` came from a `VmThread` (every thread pointer handlers and slow paths receive did),
    /// and no other reference to that state is used while the result is.
    #[inline(always)]
    pub const unsafe fn from_thread<'a>(th: *mut Thread) -> &'a mut Self {
        // SAFETY: `Thread` is the first field of `Rt`, which is the first field of this
        // `#[repr(C)]` struct (caller contract for the provenance and exclusivity).
        unsafe { &mut *th.cast::<Self>() }
    }

    /// The interpreter state around a runtime, for code that receives `&mut Rt` (the call
    /// hook, native methods of the runtime types).
    ///
    /// # Safety
    /// `rt` is the `rt` field of a live `VmThread` (true of every runtime this crate
    /// creates), and the caller uses only the returned reference until it is dropped.
    #[inline(always)]
    pub const unsafe fn from_rt(rt: &mut Rt) -> &mut Self {
        // SAFETY: `rt` is the first field of a `#[repr(C)]` `VmThread` (caller contract).
        unsafe { &mut *ptr::from_mut(rt).cast::<Self>() }
    }

    /// The thread pointer handed to drivers, handlers and slow paths.
    #[inline(always)]
    pub const fn thread_ptr(&mut self) -> *mut Thread {
        ptr::from_mut(self).cast::<Thread>()
    }

    /// Start-up settings.
    #[inline]
    pub const fn config(&self) -> &VmConfig {
        &self.config
    }

    /// The dispatch table threaded handlers jump through.
    #[inline(always)]
    pub(crate) const fn dispatch_table(&self) -> *const Entry {
        self.table.as_ptr()
    }

    /// The `--cache-stats` counters, when that mode is on.
    pub fn cache_stats(&self) -> Option<&CacheStats> {
        self.cache_stats.as_deref()
    }

    /// The `--cache-stats` counters, mutably (quickening and the counting driver).
    pub(crate) fn cache_stats_mut(&mut self) -> Option<&mut CacheStats> {
        self.cache_stats.as_deref_mut()
    }

    /// One fair coin flip from `--deopt-stress`'s seeded xorshift generator.
    pub(crate) const fn deopt_coin(&mut self) -> bool {
        let mut x = self.deopt_rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.deopt_rng = x;
        x & 1 == 1
    }

    /// Replaces the dispatch table (D6): tracing hooks, profilers and the step-reenter mode
    /// install whole tables; running handlers pick the new entries at their next dispatch.
    pub const fn set_dispatch(&mut self, table: &[Entry; 256]) {
        self.table = *table;
    }

    /// The `run_match` instantiation the `match` driver should run now
    /// ([`crate::dispatch::match_key`]).
    #[inline(always)]
    pub(crate) const fn match_key(&self) -> u8 {
        self.match_key
    }

    /// Whether the recording dispatch state is installed (`--record` or a JIT recording).
    #[inline(always)]
    pub(crate) const fn recording(&self) -> bool {
        self.match_key & 0x0f == RECORD
    }

    /// Suspends the JIT engine's active recording, if any (a `--record` text recording is
    /// left alone), for a nested activation: the normal dispatch state is installed until
    /// [`Self::resume_jit_recording`]. True when it suspended one.
    pub(crate) fn suspend_jit_recording(&mut self) -> bool {
        let Some(engine) = self.jit else {
            return false;
        };
        // SAFETY: a registered engine lives as long as this thread.
        let records = unsafe { engine.as_ref() }.record_sink().is_some();
        if !self.recording() || !records || self.hot.recording() {
            return false;
        }
        self.recording_suspended += 1;
        self.refresh_dispatch();
        true
    }

    /// Ends a suspension of [`Self::suspend_jit_recording`]: the recording dispatch state is
    /// installed again if the recording is still active.
    pub(crate) fn resume_jit_recording(&mut self) {
        self.recording_suspended = self.recording_suspended.saturating_sub(1);
        self.refresh_dispatch();
    }

    /// Installs the dispatch state the thread's modes ask for (D6), in place: the tracing
    /// table while a tracing function is active (`sys.settrace` & co.), else the recording
    /// table while a loop is recorded (`--record`), else the configured table (step-reenter,
    /// `--cache-stats`, `--deopt-stress`, or the plain threaded table); and the matching
    /// `run_match` key. Running threaded handlers pick the new table at their next dispatch;
    /// a running `match` driver leaves at its next out-of-line step and re-enters with the
    /// new key.
    pub(crate) fn refresh_dispatch(&mut self) {
        let config = self.config;
        let tracing = self.trace.active();
        let jit_records = self.recording_suspended == 0
            && self.jit.is_some_and(|engine| {
                // SAFETY: a registered engine lives as long as this thread.
                unsafe { engine.as_ref() }.record_sink().is_some()
            });
        let recording = !tracing && (self.hot.recording() || jit_records);
        self.table = if tracing {
            TRACING
        } else if recording {
            RECORDING
        } else if config.step_reenter {
            STEPPING
        } else if config.cache_stats {
            COUNTING
        } else if config.quicken == Quicken::DeoptStress {
            STRESS
        } else {
            THREADED
        };
        let step = config.step_reenter || tracing;
        let mode = if recording {
            RECORD
        } else if config.cache_stats {
            // Execution counts are not collected under step-reenter (caches.md §5).
            if step { PLAIN } else { COUNT }
        } else if config.quicken == Quicken::DeoptStress {
            DEOPT
        } else {
            PLAIN
        };
        self.match_key = match_key(step, mode);
    }

    /// Switches every driver of this thread into or out of tracing (`sys.settrace` & co.,
    /// [`crate::trace`]); the caller has updated `trace` first. With tracing on, the threaded
    /// table becomes [`TRACING`] (every handler leaves at the instruction boundary before
    /// running anything) and the `match` driver steps, so `dispatch::execute` calls
    /// `trace::before_instruction` before each instruction; switching on also aborts an
    /// active `--record` recording. Off restores the configured table.
    pub(crate) fn set_tracing(&mut self, on: bool) {
        if on {
            crate::record::abort(self, "tracing started");
        }
        if let Some(engine) = self.jit {
            // SAFETY: a registered engine lives as long as this thread; its methods take
            // `&self` and may be called with the thread borrowed (`jit_api` module docs).
            let engine = unsafe { engine.as_ref() };
            if on {
                engine.inhibit(self);
            } else {
                engine.resume(self);
            }
        }
        self.refresh_dispatch();
    }

    /// Registers `engine` as this thread's JIT ([`crate::jit_api`]); a previously registered
    /// engine is flushed (its anchors unpatched) and dropped.
    pub fn set_jit_engine(&mut self, engine: Box<dyn JitEngine>) {
        self.drop_jit_engine();
        // The thread owns the allocation from here on; `drop_jit_engine` turns it back into the
        // box and frees it.
        let engine = NonNull::from(Box::leak(engine));
        self.jit = Some(engine);
        if self.trace.active() {
            // SAFETY: the engine was just registered and lives as long as this thread.
            unsafe { engine.as_ref() }.inhibit(self);
        }
        self.refresh_dispatch();
    }

    /// The JIT engine started or stopped recording (its [`JitEngine::record_sink`] changed):
    /// installs the matching dispatch state.
    pub fn jit_recording_changed(&mut self) {
        self.refresh_dispatch();
    }

    /// The registered JIT engine, if any, as the raw pointer the thread owns: valid until the
    /// thread is dropped or another engine is registered.
    #[inline]
    pub const fn jit_engine_ptr(&self) -> Option<NonNull<dyn JitEngine>> {
        self.jit
    }

    /// Flushes and frees the registered engine, if any.
    fn drop_jit_engine(&mut self) {
        if let Some(engine) = self.jit.take() {
            // SAFETY: the pointer came from `Box::into_raw` in `set_jit_engine` and is dropped
            // once, here; nothing else holds it now that the field is cleared.
            let engine = unsafe { Box::from_raw(engine.as_ptr()) };
            engine.flush(self);
        }
    }

    /// Makes the next materialisation of a code object's cache arrays
    /// ([`crate::code::materialise`]) raise `MemoryError` as a failed allocation would: the
    /// testing hook for that path (no allocation can be made to fail on demand otherwise).
    pub const fn fail_next_materialisation(&mut self) {
        self.fail_materialise = true;
    }

    /// Consumes [`Self::fail_next_materialisation`]'s request.
    pub(crate) const fn take_materialise_failure(&mut self) -> bool {
        replace(&mut self.fail_materialise, false)
    }

    /// Hot-counter trips so far: `(loop trips, function-entry trips)`.
    pub const fn hot_trips(&self) -> (u64, u64) {
        (self.hot.loop_trips, self.hot.entry_trips)
    }

    /// Creates (truncates) `path` and makes it the `--record=FILE` output; `OSError` when it
    /// cannot be created. Only meaningful with [`Record::File`].
    pub fn set_record_file(&mut self, path: &str) -> PyResult<()> {
        let Some(recorder) = self.hot.recorder.as_mut() else {
            return Ok(());
        };
        recorder.open_file(path).map_err(|error| {
            self.rt.raise(
                Exc::OSError,
                format!("cannot open record file {path}: {error}"),
            )
        })
    }

    /// The recorder text written so far under [`Record::Buffer`], emptied; empty in every
    /// other mode.
    pub fn take_recording(&mut self) -> String {
        self.hot
            .recorder
            .as_mut()
            .map_or_default(|recorder| recorder.take_buffer())
    }

    /// Loads a compiled code unit (and its nested units) as a `Code` object.
    pub fn load_code(&mut self, unit: &CodeUnit) -> PyResult<Gc<Code>> {
        code::load(self, unit)
    }

    /// Adds the entries of `methods` to the namespace of a builtin runtime type (`function`,
    /// `code`, `cell`, `module`, `generator`, …) and refreshes its slots and version. The
    /// builtins crate calls this once per type at start-up.
    pub fn install_methods(
        &mut self,
        builtin: BuiltinType,
        methods: &'static [MethodDef],
    ) -> PyResult<()> {
        let rt = &mut self.rt;
        let ty = rt.ty(builtin);
        let Some(namespace) = Gc::<Dict>::downcast(ty.dict.get()) else {
            return Err(rt.raise(Exc::SystemError, "type namespace missing after bootstrap"));
        };
        for def in methods {
            let key = intern::intern_static(rt, def.name)?;
            let value = descr::from_method_def(rt, ty, def)?;
            dict::setitem(rt, namespace, key, value)?;
        }
        slots::type_modified(rt, ty, Change::Hierarchy)
    }

    /// The `builtins` dict functions fall back to, or `None` before the builtins crate ran.
    #[inline]
    pub const fn builtins(&self) -> Value {
        self.builtins
    }

    /// Installs the `builtins` dict.
    pub const fn set_builtins(&mut self, builtins: Value) {
        self.builtins = builtins;
    }

    /// `sys.modules`, or `None` before the import system ran.
    #[inline]
    pub const fn modules(&self) -> Value {
        self.modules
    }

    /// Installs `sys.modules`.
    pub const fn set_modules(&mut self, modules: Value) {
        self.modules = modules;
    }

    /// The interpreter's own `sys` module (`None` until the builtins crate installs it):
    /// what `print`, `input` and the `sys` internals use, as CPython reaches `sys` through the
    /// interpreter state even after `sys.modules['sys']` is deleted or replaced.
    #[inline]
    pub const fn sys_module(&self) -> Value {
        self.sys_module
    }

    /// Records the canonical `sys` module (once, at install).
    #[inline]
    pub const fn set_sys_module(&mut self, module: Value) {
        self.sys_module = module;
    }

    /// The object `Constant::Intrinsic(intrinsic)` materialises to; `UNBOUND` until
    /// installed.
    #[inline]
    pub const fn intrinsic(&self, intrinsic: Intrinsic) -> Value {
        self.intrinsics[intrinsic_index(intrinsic)]
    }

    /// Installs the object for an intrinsic (the builtins crate does, for all but
    /// `StopAsyncIteration`, before any code is loaded).
    pub const fn set_intrinsic(&mut self, intrinsic: Intrinsic, value: Value) {
        self.intrinsics[intrinsic_index(intrinsic)] = value;
    }

    /// The object `LOAD_COMMON_CONST` loads for `id`; `UNBOUND` until installed.
    #[inline]
    pub const fn common_const(&self, id: CommonConst) -> Value {
        self.common[id as usize]
    }

    /// Installs a common constant (the builtins crate installs `all` and `any`).
    pub const fn set_common_const(&mut self, id: CommonConst, value: Value) {
        self.common[id as usize] = value;
    }

    /// Installs the hook that runs Python signal handlers when `POLL_SIGNAL` is set.
    pub const fn set_signal_hook(&mut self, hook: Option<SignalHook>) {
        self.signal_hook = hook;
    }

    /// Delivers `exception` (an instance) to be raised at this thread's next poll.
    pub fn request_async_exception(&mut self, exception: Value) {
        self.async_exc = exception;
        self.rt.th.request_poll(Thread::POLL_ASYNC_EXC);
    }

    /// A fresh `Function.version` tag; 0 once the counter is exhausted ("never cache").
    pub const fn new_function_version(&mut self) -> u32 {
        // Never `u32::MAX` (`quicken::POISON`): after `u32::MAX - 1` every version is 0.
        let version = self.next_function_version;
        if version != 0 {
            self.next_function_version = if version >= u32::MAX - 1 {
                0
            } else {
                version + 1
            };
        }
        version
    }

    /// `sys.exception()`: the first non-`None` handled exception from the top down.
    pub const fn handled_exception(&self) -> Value {
        let mut entry = self.exc_top.get();
        while !entry.is_null() {
            // SAFETY: linked entries live in this state or in running generators.
            let current = unsafe { &*entry };
            if !current.value().is_none() {
                return current.value();
            }
            entry = current.previous.get();
        }
        Value::NONE
    }

    /// The top entry's value (what `EXC_ENTER` saves).
    #[inline]
    pub const fn top_handled(&self) -> Value {
        // SAFETY: the top entry is linked, hence live.
        unsafe { &*self.exc_top.get() }.value()
    }

    /// Replaces the top entry's value (`EXC_ENTER`, `EXC_LEAVE`).
    #[inline]
    pub fn set_top_handled(&self, value: Value) {
        // SAFETY: as above.
        unsafe { &*self.exc_top.get() }.set(&self.rt, value);
    }

    /// Links `entry` on top of the handled-exception stack (a generator starts running).
    ///
    /// # Safety
    /// `entry` is unlinked and stays at its address until [`Self::pop_handled`] unlinks it.
    pub unsafe fn push_handled(&self, entry: &ExcEntry) {
        entry.previous.set(self.exc_top.get());
        self.exc_top.set(entry);
    }

    /// Unlinks the top entry, which must be `entry` (a generator suspends or finishes).
    pub fn pop_handled(&self, entry: &ExcEntry) {
        debug_assert!(
            ptr::eq(self.exc_top.get(), entry),
            "handled-exception stack out of order"
        );
        self.exc_top.set(entry.previous.get());
        entry.previous.set(null());
    }

    /// Raises `RecursionError` when one more nested driver (F5) would exhaust the native
    /// stack budget. Independent of the Python recursion limit, which counts frames
    /// ([`crate::frame`]); callers check before pushing an `ENTRY` frame or resuming a
    /// generator from Rust.
    pub fn check_native_nesting(&mut self) -> PyResult<()> {
        self.rt.check_native_stack(" while calling a Python object")
    }

    /// Makes `exception` (an instance) pending as an exception that is propagating rather
    /// than being raised anew: the unwinder records traceback entries for it but does not
    /// set its `__context__` (`RERAISE`, `throw()` into a generator).
    pub fn raise_propagating(&mut self, exception: Value) -> Raised {
        self.last_annotated = exception;
        self.rt.raise_value(exception)
    }

    /// The exception the unwinder last chained ([`Self::raise_propagating`]).
    #[inline]
    pub const fn last_annotated(&self) -> Value {
        self.last_annotated
    }

    /// Records the exception the unwinder chained, or `None` once a handler took it.
    #[inline]
    pub const fn set_last_annotated(&mut self, exception: Value) {
        self.last_annotated = exception;
    }

    /// `sys.get_asyncgen_hooks()`: `(firstiter, finalizer)`, each `None` when unset.
    #[inline]
    pub const fn asyncgen_hooks(&self) -> (Value, Value) {
        (self.asyncgen_firstiter, self.asyncgen_finalizer)
    }

    /// `sys.set_asyncgen_hooks()`: stores both hooks (the caller validated them and kept the
    /// current value of any argument not given).
    #[inline]
    pub const fn set_asyncgen_hooks(&mut self, firstiter: Value, finalizer: Value) {
        self.asyncgen_firstiter = firstiter;
        self.asyncgen_finalizer = finalizer;
    }

    /// The value native-module state `key` holds on this thread: `Value::UNBOUND` until
    /// [`Self::set_state`] stored one (check `is_unbound()` before handing it to Python). One
    /// atomic load and one indexed load.
    #[inline]
    pub fn state(&self, key: &'static StateKey) -> Value {
        key.slot()
            .and_then(|slot| self.states.get(slot).copied())
            .unwrap_or(Value::UNBOUND)
    }

    /// Stores `value` as native-module state `key` on this thread (`UNBOUND` resets it). The
    /// table is a GC root.
    pub fn set_state(&mut self, key: &'static StateKey, value: Value) {
        let slot = key.assign_slot();
        if self.states.len() <= slot {
            self.states.resize(slot + 1, Value::UNBOUND);
        }
        self.states[slot] = value;
    }

    /// Installs the warnings machinery behind [`Self::warn`] (the builtins crate's `_warnings`),
    /// or removes it.
    pub const fn set_warning_hook(&mut self, hook: Option<WarningHook>) {
        self.warning_hook = hook;
    }

    /// Installs the audit machinery behind [`Self::audit`] (the builtins crate's
    /// `sys.audit`/`sys.addaudithook` runtime), or removes it.
    pub const fn set_audit_hook(&mut self, hook: Option<AuditHook>) {
        self.audit_hook = hook;
    }

    /// The installed audit machinery, if any.
    #[inline]
    pub const fn audit_hook(&self) -> Option<AuditHook> {
        self.audit_hook
    }

    /// Raises an audit event from Rust: CPython's `PySys_Audit(event, args)`. Without an
    /// installed hook nothing happens and the result is `Ok` (one load and one branch); `Err`
    /// means a hook raised (the exception is pending) and the caller handles it as CPython's
    /// caller does.
    #[inline]
    pub fn audit(&mut self, event: &str, args: &[Value]) -> PyResult<()> {
        match self.audit_hook {
            Some(hook) => hook(self, event, args),
            None => Ok(()),
        }
    }

    /// Installs the warnings machinery behind [`Self::warn_with_source`] (`_warnings.warn`
    /// with `source=`), or removes it.
    pub const fn set_sourced_warning_hook(&mut self, hook: Option<SourcedWarningHook>) {
        self.sourced_warning_hook = hook;
    }

    /// Issues a warning with a source object: CPython's `PyErr_ResourceWarning` /
    /// `_PyErr_WarnUnawaitedCoroutine` pattern (`warnings.warn(..., source=source)`, so
    /// `WarningMessage.source` is `source`). Uses the sourced hook when installed, else the
    /// plain one (the source is then dropped); as [`Self::warn`] otherwise.
    pub fn warn_with_source(
        &mut self,
        category: Value,
        message: &str,
        stacklevel: usize,
        source: Value,
    ) -> PyResult<()> {
        match self.sourced_warning_hook {
            Some(hook) => hook(self, category, message, stacklevel, source),
            None => self.warn(category, message, stacklevel),
        }
    }

    /// Issues a warning from Rust: CPython's `PyErr_WarnEx(category, message, stacklevel)`.
    ///
    /// `category` is a `Warning` subclass; `stacklevel` 1 attributes it to the innermost
    /// Python frame ([`Self::python_frames`]), 2 to its caller, and so on. `Err` means the
    /// warning was turned into an exception (an `error` filter), which is then pending; the
    /// caller propagates it or reports it as unraisable, as CPython's caller would. Without
    /// an installed hook nothing happens and the result is `Ok`.
    pub fn warn(&mut self, category: Value, message: &str, stacklevel: usize) -> PyResult<()> {
        match self.warning_hook {
            Some(hook) => hook(self, category, message, stacklevel),
            None => Ok(()),
        }
    }

    /// Installs (or removes) the hook that hears about automatic collections (`gc.callbacks`).
    ///
    /// After each automatic collection the root source records the heap statistics and
    /// raises `Thread::POLL_COLLECTED` (no Python runs inside a collection); the next poll
    /// calls `hook` with the latest cumulative snapshot, with no exception pending and
    /// recording suppressed while it runs. Several collections before one poll coalesce into
    /// one call: the delta is `snapshot - collection_baseline()`. Installing baselines the
    /// current statistics, so earlier collections are never reported. The hook reports its
    /// own errors; an exception it leaves pending is discarded.
    pub fn set_collection_hook(&mut self, hook: Option<CollectionHook>) {
        self.collection_hook = hook;
        self.collection_pending = None;
        self.collection_baseline = *self.rt.heap().stats();
    }

    /// The statistics the previous hook call (or the hook's installation) saw: the start of
    /// the delta the current call reports.
    pub const fn collection_baseline(&self) -> &HeapStats {
        &self.collection_baseline
    }

    /// Stops (`true`) or resumes (`false`) recording collections for the collection hook;
    /// collection itself is unaffected. `gc.collect()` brackets its explicit collection with
    /// it. A collection that happens while suppressed is never reported.
    pub const fn suppress_collection_notifications(&mut self, suppressed: bool) {
        self.collections_suppressed = suppressed;
    }

    /// Calls the collection hook with the recorded snapshot, if any.
    fn deliver_collections(&mut self) {
        let Some(hook) = self.collection_hook else {
            return;
        };
        let Some(snapshot) = self.collection_pending.take() else {
            return;
        };
        let suppressed = replace(&mut self.collections_suppressed, true);
        hook(self, &snapshot);
        self.collections_suppressed = suppressed;
        if self.rt.is_pending() {
            self.rt.clear_exception();
        }
        self.collection_baseline = snapshot;
    }

    /// Registers `hook` to run when the program ends ([`crate::program::run_file`] runs the
    /// hooks on every exit path, after an uncaught exception's traceback). Hooks run in
    /// reverse registration order, each at most once; a hook registered while they run runs
    /// next. A hook reports its own errors (for example through
    /// [`crate::traceback::write_unraisable_message`]); an exception it leaves pending is
    /// discarded, and nothing a hook does changes the exit status. Hooks that have not run
    /// when the thread is dropped (an embedder that never called `run_file`) run from `Drop`,
    /// unless a panic is unwinding; cleanup that must happen even then belongs in
    /// [`Self::at_teardown`].
    pub fn at_exit(&mut self, hook: ExitHook) {
        self.exit_hooks.push(hook);
    }

    /// `sys.is_finalizing()`: true once [`crate::program::run_file`] has run the exit hooks,
    /// for the shutdown work after them (the Phase 7 finalisation of remaining objects).
    /// As in CPython 3.14.6, the exit hooks themselves (`atexit` callbacks) still see
    /// `False`.
    pub const fn is_finalizing(&self) -> bool {
        self.finalizing
    }

    /// Marks the interpreter as finalizing (see [`Self::is_finalizing`]).
    pub(crate) const fn set_finalizing(&mut self) {
        self.finalizing = true;
    }

    /// Registers native-only cleanup to run when this thread is dropped.
    ///
    /// Teardown hooks run in reverse registration order, each once, from `Drop`, after any
    /// exit hooks that had not run yet and before anything is torn down, **even while a panic
    /// unwinds** (when exit hooks are skipped). They must not run Python, raise, or rely on the
    /// heap staying consistent: they exist to undo process-global registrations that point
    /// into this thread (a signal handler's pointer to the poll word, …).
    pub fn at_teardown(&mut self, hook: TeardownHook) {
        self.teardown_hooks.push(hook);
    }

    /// Runs and removes the exit hooks (see [`Self::at_exit`]).
    pub fn run_exit_hooks(&mut self) {
        while let Some(hook) = self.exit_hooks.pop() {
            hook(self);
            if self.rt.is_pending() {
                self.rt.clear_exception();
            }
        }
    }

    /// Registers the initialiser of native module `name` (replacing an earlier one). The table
    /// is Rust-only: the import system calls the entry when `name` is first imported.
    pub fn register_native_initializer(&mut self, name: &'static str, entry: NativeModule) {
        self.native_modules.insert(name, entry);
    }

    /// The initialiser registered for native module `name`.
    pub fn native_initializer(&self, name: &str) -> Option<NativeModule> {
        self.native_modules.get(name).copied()
    }

    /// The names of the registered native modules in sorted order
    /// (`sys.builtin_module_names`).
    pub fn native_initializer_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.native_modules.keys().copied()
    }

    /// Registers `ty` under `key` for this thread, replacing an earlier registration
    /// ([`crate::registry`]). Install functions call it once per type.
    pub fn register_type(&mut self, key: &'static TypeKey, ty: Gc<Type>) {
        let slot = key.assign_slot();
        if self.types.len() <= slot {
            self.types.resize(slot + 1, Value::NONE);
        }
        self.types[slot] = ty.value(&self.rt);
    }

    /// The type registered under `key` on this thread, or `None` before its install ran:
    /// one atomic load and one indexed load.
    #[inline]
    pub fn registered_type(&self, key: &'static TypeKey) -> Option<Gc<Type>> {
        let value = *self.types.get(key.slot()?)?;
        if value.is_none() {
            return None;
        }
        // SAFETY: the table holds only type objects or `None`, and it is a root, so the type
        // is live.
        Some(unsafe { Gc::from_header(NonNull::new_unchecked(value.as_ptr::<GcHeader>())) })
    }

    /// True when `value`'s type is exactly the type registered under `key` (false before the
    /// registration): the exactness check handlers and native methods use for these types.
    #[inline]
    pub fn is_registered_exact(&self, value: Value, key: &'static TypeKey) -> bool {
        self.registered_type(key)
            .is_some_and(|ty| self.rt.type_of(value) == ty)
    }

    /// Services the collector's queues (`POLL_WEAKREF`, gc.md "Phase 7 design" (d)): the
    /// queued weak-reference callbacks first, then every queued finalizer, in queue order:
    /// generators, coroutines and async generators through [`generator::finalize`], every
    /// other object through `objects::finalize::finalize` (`__del__`, native resources).
    /// Finalizers report their own errors as unraisable; nothing is pending afterwards. Called
    /// by the poll service, by `gc.collect()` after its collection, and at exit. Must be called
    /// with no exception pending; a nested call returns at once (the outer one drains).
    pub fn service_collector_queues(&mut self) -> PyResult<()> {
        if self.servicing_queues {
            return Ok(());
        }
        self.servicing_queues = true;
        self.rt.service_weakref_callbacks();
        while let Some(object) = self.rt.heap_mut().pop_finalizer() {
            // The popped object stays alive through this local (conservative stack scan).
            let value = Value::heap(Kind::Obj, object.as_ptr());
            if let Some(generator) = generator::AnyGen::downcast(value) {
                // Warnings it issues ("coroutine ... was never awaited") are attributed like
                // other finalizers': never into the interrupted frame's `__warningregistry__`.
                let previous = self.rt.enter_finalizer();
                generator::finalize(self, generator);
                self.rt.leave_finalizer(previous);
            } else {
                finalize::finalize(&mut self.rt, object);
            }
            if self.rt.is_pending() {
                self.rt.clear_exception();
            }
            // Finalizers may queue more weak callbacks (their objects' references).
            self.rt.service_weakref_callbacks();
        }
        self.rt.service_capi();
        self.servicing_queues = false;
        Ok(())
    }

    /// The native-stack floor of the innermost running driver: the address of the
    /// callee-saved-register snapshot `frame::run_nested` captured when it entered the driver
    /// (null when no driver runs). An explicit `gc.collect()` scans the native stack only from
    /// here upward (`Heap::collect_with_native_floor`): by the invariant of vm.md §13, the
    /// native frames below it (the driver, handlers, the slow path, the call dispatch and the
    /// native function) hold no heap value that is not also in the value stack, a code
    /// constant or a registered root.
    #[inline]
    pub const fn driver_native_sp(&self) -> *const u8 {
        self.driver_native_sp
    }

    /// Replaces the driver floor, returning the previous one (`frame::run_nested`).
    pub(crate) const fn swap_driver_native_sp(&mut self, floor: *const u8) -> *const u8 {
        replace(&mut self.driver_native_sp, floor)
    }

    /// Installs the routine that flushes the standard streams (the I/O layer's
    /// `sys.stdout`/`sys.stderr` buffers), run at CPython's flush points by
    /// [`Self::flush_std_streams`].
    pub const fn set_flush_hook(&mut self, hook: Option<ExitHook>) {
        self.flush_hook = hook;
    }

    /// Flushes the standard streams: the flush hook (if installed; an exception it leaves is
    /// discarded), then Rust's own stdout and stderr.
    pub fn flush_std_streams(&mut self) {
        if let Some(hook) = self.flush_hook {
            hook(self);
            if self.rt.is_pending() {
                self.rt.clear_exception();
            }
        }
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
    }

    /// Runs the finalizers due at interpreter exit (gc.md "Phase 7 design" (d), CPython's
    /// `_PyGC_CollectNoFail` at shutdown): a full collection, its queues, then every registered
    /// object not finalized yet (suspended generators inside try/with, coroutines never
    /// awaited, objects with `__del__`, …) in registration order, and the queues again.
    pub fn finalize_at_exit(&mut self) {
        if self.rt.is_pending() {
            self.rt.clear_exception();
        }
        self.rt.collect();
        let _ = self.service_collector_queues();
        self.rt.heap_mut().queue_all_finalizers();
        let _ = self.service_collector_queues();
    }

    /// The `--cache-stats` report on stderr, when that mode is on.
    pub fn print_cache_stats(&self) {
        if let Some(stats) = self.cache_stats() {
            eprint!("{}", stats.report());
        }
    }

    /// The `--gc-stats` line on stderr, when that mode is on (the harness parses it):
    /// `gc-stats minor=N major=N slices=N promoted=N peak_committed_bytes=N max_pause_us=N
    /// total_pause_us=N pause_histogram=N,N,…` (bucket `i`: pauses of `2**i` to `2**(i+1)`
    /// microseconds).
    pub fn print_gc_stats(&self) {
        if self.config.gc_stats {
            eprintln!("{}", gc_stats_line(self.rt.heap().stats()));
        }
    }

    /// Services the poll bits (D5): see [`crate::slow::service_poll`].
    pub fn service_poll(&mut self) -> PyResult<()> {
        let bits = self.rt.th.pending_poll();
        // The weak-reference and collection bits are cleared by their services, and a
        // collection run here may raise them again.
        self.rt
            .th
            .clear_poll(bits & !(Thread::POLL_WEAKREF | Thread::POLL_COLLECTED));
        if bits & Thread::POLL_GC != 0 {
            self.rt.collect();
        }
        if self.rt.th.pending_poll() & Thread::POLL_WEAKREF != 0 {
            // While `gc.disable()` is in effect no collector-driven Python code runs from a
            // poll, as in CPython where only collections run callbacks then:
            // `weakref.finalize._exitfunc` disables gc so callbacks cannot change its registry
            // while it iterates; queued work runs at `gc.enable()` (which re-raises the poll),
            // `gc.collect()` and exit.
            if self.rt.heap().automatic_collection() {
                self.service_collector_queues()?;
            } else {
                self.rt.th.clear_poll(Thread::POLL_WEAKREF);
            }
        }
        if self.rt.th.pending_poll() & Thread::POLL_COLLECTED != 0 {
            self.rt.th.clear_poll(Thread::POLL_COLLECTED);
            self.deliver_collections();
        }
        if bits & Thread::POLL_SIGNAL != 0
            && let Some(hook) = self.signal_hook
        {
            hook(self)?;
        }
        if bits & Thread::POLL_ASYNC_EXC != 0 {
            let exception = replace(&mut self.async_exc, Value::NONE);
            if !exception.is_none() {
                return Err(self.rt.raise_value(exception));
            }
        }
        Ok(())
    }
}

impl Drop for VmThread {
    /// The end of the thread's life: exit hooks that have not run yet (skipped while a panic
    /// unwinds, since they may run Python), then the teardown hooks (always), then the
    /// collector's root source; the heap and the stack mapping are freed after this.
    fn drop(&mut self) {
        if !thread::panicking() {
            self.run_exit_hooks();
        }
        while let Some(hook) = self.teardown_hooks.pop() {
            hook(self);
        }
        self.drop_jit_engine();
        // SAFETY: removing the source is always allowed; the heap drops right after this.
        unsafe { self.rt.heap_mut().set_root_source(None) };
    }
}

impl fmt::Debug for VmThread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VmThread")
            .field("config", &self.config)
            .field("th", &self.rt.th)
            .finish_non_exhaustive()
    }
}

/// Position of an intrinsic in [`VmThread`]'s table.
const fn intrinsic_index(intrinsic: Intrinsic) -> usize {
    match intrinsic {
        Intrinsic::StopAsyncIteration => 0,
        Intrinsic::PrintExpr => 1,
        Intrinsic::TypeVar => 2,
        Intrinsic::TypeVarWithBound => 3,
        Intrinsic::TypeVarWithConstraints => 4,
        Intrinsic::ParamSpec => 5,
        Intrinsic::TypeVarTuple => 6,
        Intrinsic::SetTypeParamDefault => 7,
        Intrinsic::SubscriptGeneric => 8,
        Intrinsic::TypeAlias => 9,
    }
}

/// The class name of the pending exception, for start-up errors.
fn pending_name(rt: &Rt) -> String {
    rt.exception_class().map_or_else(
        || "an unknown exception".to_owned(),
        |class| class.display_name().to_string(),
    )
}

/// The collector's view of a [`VmThread`]: a separate field, so reporting borrows nothing an
/// allocation in progress holds.
struct VmRoots {
    vm: *mut VmThread,
}

impl RootSource for VmRoots {
    fn report(&mut self, roots: &mut Roots<'_>) {
        let vm = self.vm;
        // SAFETY: the state is live while its heap collects. An allocation in progress holds
        // `&mut Rt`; `Rt::report_roots` reads only fields allocation leaves alone, the stack
        // scan reads the thread's frame pointers and the frames themselves, and the rest are
        // fields of `VmThread` outside `Rt`.
        unsafe {
            Rt::report_roots(&raw const (*vm).rt, roots);
            frame::report_stack(&raw mut (*vm).rt.th, roots);
            roots.value((*vm).exc_bottom.value());
            roots.value((*vm).builtins);
            roots.value((*vm).modules);
            roots.value((*vm).sys_module);
            roots.value((*vm).async_exc);
            roots.value((*vm).last_annotated);
            roots.value((*vm).asyncgen_firstiter);
            roots.value((*vm).asyncgen_finalizer);
            roots.values(&(*vm).types);
            roots.values(&(*vm).states);
            roots.values(&(*vm).intrinsics);
            roots.values(&(*vm).common);
            if let Some(engine) = (*vm).jit {
                // `gc.collect()` brackets its collection with suppressed notifications.
                engine
                    .as_ref()
                    .report_roots(roots, (*vm).collections_suppressed);
            }
        }
    }

    fn collection_finished(&mut self, stats: &HeapStats) {
        let vm = self.vm;
        // SAFETY: as in `report`; the fields written are outside `Rt`, and the poll word is
        // atomic. Nothing here allocates or runs Python.
        unsafe {
            if (*vm).collection_hook.is_some() && !(*vm).collections_suppressed {
                (*vm).collection_pending = Some(*stats);
                (*vm).rt.th.request_poll(Thread::POLL_COLLECTED);
            }
            if stats.finalizers_pending > 0 {
                (*vm).rt.th.request_poll(Thread::POLL_WEAKREF);
            }
        }
    }

    fn sweep_weak(&mut self, liveness: &Liveness<'_>) {
        // SAFETY: as in `report`; the interned-string table and the JIT engine's traces are
        // touched, neither allocates nor runs Python.
        unsafe {
            Rt::sweep_weak(&raw mut (*self.vm).rt, liveness);
            if let Some(engine) = (*self.vm).jit {
                engine.as_ref().sweep_weak(liveness);
            }
        }
    }
}

/// The `--gc-stats` line for `stats` (no trailing newline).
pub fn gc_stats_line(stats: &HeapStats) -> String {
    let histogram: Vec<String> = stats.pause_histogram.iter().map(u64::to_string).collect();
    format!(
        "gc-stats minor={} major={} slices={} promoted={} peak_committed_bytes={} max_pause_us={} total_pause_us={} pause_histogram={}",
        stats.minor_collections,
        stats.major_collections,
        stats.mark_slices,
        stats.promoted_objects,
        stats.peak_committed_bytes,
        stats.max_pause.as_micros(),
        stats.total_pause.as_micros(),
        histogram.join(","),
    )
}

/// The runtime's import hook (`Rt::import_module`, CPython's `PyImport_Import`): imports
/// `name` (an absolute, possibly dotted module name) through the default importer
/// ([`import::import_name`] with empty globals and fromlist, level 0) and returns
/// `sys.modules[name]` (`KeyError: name` when the import left no entry there).
fn import_hook(rt: &mut Rt, name: Value) -> PyResult<Value> {
    // SAFETY: the hook is installed only on runtimes that `VmThread::new` embeds.
    let vm = unsafe { VmThread::from_rt(rt) };
    let globals = dict::new(&mut vm.rt)?;
    let fromlist = tuple::from_slice(&mut vm.rt, &[])?;
    let level = Value::int(0).expect("0 is an immediate int");
    import::import_name(vm, name, globals, Value::NONE, fromlist, level)?;
    let found = match Gc::<Dict>::downcast(vm.modules()) {
        Some(modules) => dict::lookup(&mut vm.rt, modules, name)?,
        None => None,
    };
    found.ok_or_else(|| vm.rt.raise(Exc::KeyError, name))
}

/// The runtime's generator `next` hook (`container::next` on a generator, CPython's
/// `gen_iternext`): resumes it directly ([`generator::send`] with `None`), without the native
/// `__next__` call path. A yield is `Some(item)`; a return of `None` is `None` with no
/// exception; a return of another value raises `StopIteration(value)`.
fn generator_next_hook(rt: &mut Rt, iterator: Value) -> PyResult<Option<Value>> {
    // SAFETY: the hook is installed only on runtimes that `VmThread::new` embeds.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(object) = generator::AnyGen::downcast(iterator) else {
        return Ok(None);
    };
    match generator::send(vm, object, Value::NONE)? {
        generator::Sent::Yielded(item) => Ok(Some(item)),
        generator::Sent::Returned(value) if value.is_none() => Ok(None),
        generator::Sent::Returned(value) => {
            let stop = vm.rt.ty(BuiltinType::StopIteration).value(&vm.rt);
            let exception = call::call(&mut vm.rt, stop, &[value], Value::NONE)?;
            Err(vm.rt.raise_value(exception))
        }
    }
}

/// The runtime's unraisable hook: an exception the objects crate cannot propagate (a
/// `__release_buffer__` error, …) goes through [`traceback::report_unraisable_exception`],
/// so `sys.unraisablehook` or CPython's default output reports it.
fn unraisable_hook(rt: &mut Rt, exception: Value, object: Value, message: &str) {
    // SAFETY: the hook is installed only on runtimes that `VmThread::new` embeds.
    let vm = unsafe { VmThread::from_rt(rt) };
    traceback::report_unraisable_exception(vm, exception, object, message);
}

/// The runtime's call hook (objects-api §2.1): Python functions run in this interpreter
/// through a nested `ENTRY` frame; every other callable goes to `objects::call::call`, which
/// sends Python functions back here, so neither side loops.
fn call_hook(rt: &mut Rt, callable: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    if callable.is_func() {
        // SAFETY: the hook is installed only on runtimes that `VmThread::new` embeds.
        let vm = unsafe { VmThread::from_rt(rt) };
        return call_python(vm, callable, args, kwnames);
    }
    call::call(rt, callable, args, kwnames)
}
