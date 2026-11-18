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
use core::hint::black_box;
use core::mem::{offset_of, replace};
use core::ptr::{self, NonNull, null, null_mut};
use core::sync::atomic::{AtomicU32, Ordering};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::io::{self, Write};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use abi::{CommonConst, Entry, GcHeader, Kind, Thread, Value};
use compiler::{CodeUnit, Intrinsic};
use gc::{HeapConfig, HeapError, HeapStats, Liveness, NativeFloor, RootSource, Roots};
use objects::dict::{self, Dict};
use objects::layout::object_of;
use objects::slots::{self, Change};
use objects::string::{self, Str};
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
use crate::gil::{self, Gil, Wait, WaitWord};
use crate::hot::{DEFAULT_HOT_FUNC, DEFAULT_HOT_LOOP, HotState};
use crate::jit_api::JitEngine;
use crate::native::{NativeInit, NativeModule};
use crate::quicken::CacheStats;
use crate::registry::{StateKey, TypeKey};
use crate::stack::STACK_BYTES;
use crate::threads::{ParkingLot, THREAD_POLL_BITS, ThreadKind, ThreadState, Threads};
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
/// `--baseline-hotfunc` default: entries of a code object before the baseline tier compiles
/// it (docs/design/baseline-tier.md §9.1).
pub const DEFAULT_BASELINE_HOTFUNC: u16 = 100;
/// `--baseline-maxmcode` default: bytes of machine code one thread's baseline tier may hold.
pub const DEFAULT_BASELINE_MAXMCODE: usize = 16 << 20;

/// Whether the baseline tier compiles code (`--baseline=off|on|always`,
/// docs/design/baseline-tier.md).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Baseline {
    /// No baseline tier.
    #[default]
    Off,
    /// Code objects are compiled when their entry counter trips.
    On,
    /// Every code object is compiled at its first entry.
    Always,
}

/// [`VmConfig::jit_dump`] bit: print each recorded trace's IR to stdout (`--jit-dump=ir`).
pub const JIT_DUMP_IR: u8 = 1;
/// [`VmConfig::jit_dump`] bit: print each trace's and baseline function's machine code to
/// stdout, disassembled and annotated with its IR, exits and bytecode (`--jit-dump=asm`).
pub const JIT_DUMP_ASM: u8 = 2;
/// [`VmConfig::jit_dump`] bit: print trace events (start, abort, install, exit, flush;
/// `--jit-dump=trace`) to stderr.
pub const JIT_DUMP_TRACE: u8 = 4;
/// [`VmConfig::jit_dump`] bit: print the bytecode of each code object the JIT first compiles
/// machine code for to stdout (`--jit-dump=bc`).
pub const JIT_DUMP_BC: u8 = 8;

/// What the JIT tells external profilers about its machine code (`--jit-perf`,
/// docs/contracts/jit.md §10.5 "Profiler hooks").
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum JitPerf {
    /// Nothing.
    #[default]
    Off,
    /// `--jit-perf` / `--jit-perf=jitdump`: a jitdump file with code bytes and IR line tables
    /// (samply, `perf inject -j`), a samply marker file and per-trace IR listings.
    Jitdump,
    /// `--jit-perf=map`: `/tmp/perf-<pid>.map` symbol lines (`perf report` without inject).
    Map,
}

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
    /// ([`crate::jit_api`]); off in [`VmConfig::default`], on by default on the command line
    /// ([`crate::program::TIERS_BY_DEFAULT`]).
    pub jit: bool,
    /// `--jit-stress`: hot thresholds of 2, and the engine refuses entries and takes guards
    /// at random (implies `jit`).
    pub jit_stress: bool,
    /// `--jit-dump=ir,asm,bc,trace`: [`JIT_DUMP_IR`] | [`JIT_DUMP_ASM`] | [`JIT_DUMP_BC`] |
    /// [`JIT_DUMP_TRACE`].
    pub jit_dump: u8,
    /// `--jit-perf[=jitdump|map]`: profiler hooks ([`JitPerf`]).
    pub jit_perf: JitPerf,
    /// `--jit-hotloop=N`: taken back edges of one loop header before the JIT records it
    /// (with `jit`; replaces `hot_loop`).
    pub jit_hotloop: u16,
    /// `--jit-maxmcode=N` (MiB on the command line): the machine-code limit in bytes.
    pub jit_maxmcode: usize,
    /// `--baseline=off|on|always`: the baseline tier ([`Baseline`]); forced off by
    /// `--step-reenter`, `--record` and `--cache-stats`. Off in [`VmConfig::default`], on by
    /// default on the command line ([`crate::program::TIERS_BY_DEFAULT`]).
    pub baseline: Baseline,
    /// `--baseline-hotfunc=N`: entries of a code object before the tier compiles it.
    pub baseline_hotfunc: u16,
    /// `--baseline-stress`: compiled code leaves for the interpreter at random boundaries.
    pub baseline_stress: bool,
    /// `--baseline-maxmcode=N` (MiB on the command line): the tier's machine-code limit.
    pub baseline_maxmcode: usize,
    /// `PYTHONHASHSEED`; `None` picks a random `str`/`bytes` hash key.
    pub hash_seed: Option<u64>,
    /// Nested-driver limit (`sys.setrecursionlimit`).
    pub recursion_limit: u32,
    /// Native stack Rust recursion may use before raising `RecursionError`.
    pub native_stack_bytes: usize,
    /// Usable bytes of the value stack.
    pub stack_bytes: usize,
    /// Usable bytes of the value stack of every thread started after the first
    /// (docs/design/threads.md §11.1).
    pub thread_stack_bytes: usize,
    /// `--thread-stress[=SEED]`: while several threads exist, every safepoint and every
    /// release point hands the GIL to a waiting thread (docs/design/threads.md §16.2).
    pub thread_stress: Option<u64>,
}

/// [`VmConfig::thread_stack_bytes`]'s default: 16 MiB.
pub const THREAD_STACK_BYTES: usize = 16 << 20;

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
            jit_perf: JitPerf::Off,
            jit_hotloop: DEFAULT_JIT_HOTLOOP,
            jit_maxmcode: DEFAULT_JIT_MAXMCODE,
            baseline: Baseline::Off,
            baseline_hotfunc: DEFAULT_BASELINE_HOTFUNC,
            baseline_stress: false,
            baseline_maxmcode: DEFAULT_BASELINE_MAXMCODE,
            hash_seed: None,
            recursion_limit: Thread::DEFAULT_RECURSION_LIMIT,
            native_stack_bytes: RtConfig::default().native_stack_bytes,
            stack_bytes: STACK_BYTES,
            thread_stack_bytes: THREAD_STACK_BYTES,
            thread_stress: None,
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
    /// Byte offset of the handled exception, for compiled code.
    pub const VALUE_OFFSET: usize = core::mem::offset_of!(Self, value);
    /// Byte offset of the link to the entry below, for compiled code.
    pub const PREVIOUS_OFFSET: usize = core::mem::offset_of!(Self, previous);
    /// Byte offset of the owning object's header (null for the thread's entry), for compiled
    /// code.
    pub const OWNER_OFFSET: usize = core::mem::offset_of!(Self, owner);

    /// The entry below, null at the bottom or while unlinked.
    pub const fn previous(&self) -> *const Self {
        self.previous.get()
    }

    /// An entry with no handled exception, no entry below and no owner: a thread's bottom
    /// entry before it is linked.
    pub const fn unlinked() -> Self {
        Self {
            value: Cell::new(Value::NONE),
            previous: Cell::new(null()),
            owner: Cell::new(null_mut()),
        }
    }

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

/// Makes a signal pending as if it arrived, without running its handler
/// ([`VmThread::schedule_interrupt`]).
pub type InterruptHook = fn(&mut VmThread, i32) -> PyResult<()>;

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

/// Cleanup every thread runs, under the GIL, before it ends
/// ([`VmThread::add_thread_exit_hook`]).
pub type ThreadExitHook = fn(&mut VmThread);

/// Number of compiler intrinsics ([`compiler::Intrinsic`]).
const INTRINSICS: usize = 10;

/// How many polls in a row a forced GIL switch waits for a recording to end before the
/// release aborts it (docs/design/threads.md §7.3): a loop recording ends within an iteration,
/// a recording suspended around a callee that never returns would starve the other threads.
const MAX_DEFERRED_SWITCHES: u32 = 1024;
/// How many collections may end with the collector's queues (`POLL_WEAKREF`) unserviced
/// before they request `POLL_QUEUES_DUE`, which JIT trace code leaves for (docs/contracts/jit.md
/// §10.5 "Determinism"): queued work waits at most three further collections inside traces,
/// which bounds the memory it holds (the service frees C-API objects).
const QUEUES_DUE_COLLECTIONS: u8 = 4;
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
    /// The running thread's `sys.settrace`/`sys.setprofile`/shadow-stack state
    /// ([`crate::trace`]).
    pub(crate) trace: crate::trace::TraceState,
    /// The interpreter's `sys.monitoring` event sets, shared by its threads (never swapped).
    pub(crate) monitoring: crate::trace::MonitoringSets,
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
    /// Whether baseline-tier code may run now: false while tracing, monitoring or a
    /// recording needs every instruction interpreted (kept by `refresh_dispatch`; machine
    /// code reads it, docs/design/baseline-tier.md §8.3).
    pub baseline_allowed: bool,
    /// Top of the handled-exception stack (the bottom entry is the running thread's
    /// `ThreadState::exc_bottom`).
    exc_top: Cell<*const ExcEntry>,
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
    /// Makes a signal pending ([`Self::schedule_interrupt`]).
    interrupt_hook: Option<InterruptHook>,
    /// The warnings machinery ([`Self::warn`]).
    warning_hook: Option<WarningHook>,
    /// The warnings machinery for warnings with a source ([`Self::warn_with_source`]).
    sourced_warning_hook: Option<SourcedWarningHook>,
    /// The audit machinery ([`Self::audit`]).
    audit_hook: Option<AuditHook>,
    /// The C API's function-watcher dispatcher, set while a watcher is registered.
    function_watch_hook: Option<function::FunctionWatchHook>,
    /// `gc.callbacks` delivery ([`Self::set_collection_hook`]).
    collection_hook: Option<CollectionHook>,
    /// The native asyncio's task-step protocol ([`Self::set_task_step_hooks`]).
    task_step_hooks: Option<crate::generator::TaskStepHooks>,
    /// `contextvars`' `Context.run` entry points ([`Self::set_context_hooks`]).
    context_hooks: Option<crate::frame::ContextHooks>,
    /// The statistics the last delivery (or the hook's installation) saw.
    collection_baseline: HeapStats,
    /// The latest recorded collection not delivered yet.
    collection_pending: Option<HeapStats>,
    /// True while collections are not recorded ([`Self::suppress_collection_notifications`]).
    collections_suppressed: bool,
    /// True while [`Self::service_collector_queues`] runs.
    servicing_queues: bool,
    /// Collections that ended with `POLL_WEAKREF` pending since the queues were last serviced
    /// ([`QUEUES_DUE_COLLECTIONS`]).
    queued_collections: u8,
    /// While [`Self::service_collector_queues`] runs: the frame whose poll or `gc.collect()`
    /// started it (CPython's `gcstate->frame`); null otherwise.
    gc_frame: *mut Value,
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
    /// Forced switches the GIL holder has put off in a row because a recording was in progress
    /// (reset at each hand-off; see [`MAX_DEFERRED_SWITCHES`]).
    deferred_switches: u32,
    /// Native-module initialisers by module name (Rust only; holds no GC values).
    native_modules: BTreeMap<&'static str, NativeModule>,
    /// The native modules whose initializer has run in this interpreter
    /// ([`Self::init_native`]).
    natives_initialized: BTreeSet<&'static str>,
    /// Nonzero while a native initializer runs again ([`Self::init_native`]): a type
    /// registration then keeps the earlier type.
    native_reinit: u32,
    /// Pairs `[new, kept]` of the types a repeated initialization registered and the earlier
    /// ones kept in their place, flattened; a root until the initialization ends.
    superseded_types: Vec<Value>,
    /// `--deopt-stress`'s xorshift state (never 0).
    deopt_rng: u64,
    /// Module- and class-scope name lookups (`LOAD_NAME`/`STORE_NAME`), direct-mapped by
    /// name; see [`NameSlot`].
    pub(crate) name_cache: [Cell<NameSlot>; NAME_SLOTS],
    /// `--cache-stats` counters.
    cache_stats: Option<Box<CacheStats>>,
    /// The collector's view of this state.
    roots: VmRoots,
    /// The GIL (docs/design/threads.md §4), shared with the OS threads running this
    /// interpreter.
    gil: Arc<Gil>,
    /// Threads parked until another thread wakes them ([`ParkingLot`]).
    parking: ParkingLot,
    /// Cleanup every thread runs before it ends ([`Self::add_thread_exit_hook`]).
    thread_exit_hooks: Vec<ThreadExitHook>,
    /// The per-module import locks ([`import::ModuleLocks`]).
    module_locks: import::ModuleLocks,
    /// The thread states and the one filling the active slot (docs/design/threads.md §3);
    /// they own the value stacks, so this is the last field: dropped after the heap.
    threads: Threads,
}

/// Entries of [`VmThread::name_cache`].
pub(crate) const NAME_SLOTS: usize = 256;

/// One resolution of a namespace name: the `str` whose bits are `name` is entry `index`
/// (`u32::MAX`: absent) of the dict whose keys version is `version`, recorded when the heap
/// had run `epoch` collections. A keys version is unique within a runtime and names a dict
/// with fixed key positions; no collection since means no object died, so `name` is still
/// the object the entry was recorded for.
#[derive(Clone, Copy)]
pub(crate) struct NameSlot {
    pub(crate) name: u64,
    pub(crate) epoch: u64,
    pub(crate) version: u32,
    pub(crate) index: u32,
}

impl NameSlot {
    /// Matches no name (no `str` has the bits 0).
    pub(crate) const EMPTY: Self = Self {
        name: 0,
        epoch: 0,
        version: 0,
        index: 0,
    };
}

const _: () = assert!(
    offset_of!(VmThread, rt) == 0,
    "Rt must be the first field of VmThread"
);

impl VmThread {
    /// Byte offset of the handled-exception stack's top entry pointer
    /// (`push_handled`/`pop_handled`), for compiled code.
    pub const EXC_TOP_OFFSET: usize = core::mem::offset_of!(Self, exc_top);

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
        let mut main =
            ThreadState::new(config.stack_bytes, config.deopt_seed).map_err(StartError::Stack)?;
        main.bind_current_thread(config.native_stack_bytes);
        let mut th = main.fresh_thread();
        th.recursion_limit = config.recursion_limit;
        if config.gc_verify {
            crate::frame::poison_dead_temporaries();
        }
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
            monitoring: crate::trace::MonitoringSets::new(),
            hot: HotState::new(&config),
            fail_materialise: false,
            jit: None,
            recording_suspended: 0,
            jit_stepping: false,
            baseline_allowed: true,
            deopt_rng: config.deopt_seed | 1,
            name_cache: [const { Cell::new(NameSlot::EMPTY) }; NAME_SLOTS],
            cache_stats: config.cache_stats.then(Box::default),
            config,
            exc_top: Cell::new(null()),
            builtins: Value::NONE,
            modules: Value::NONE,
            sys_module: Value::NONE,
            intrinsics: [Value::UNBOUND; INTRINSICS],
            common: [Value::UNBOUND; COMMON_CONSTS],
            async_exc: Value::NONE,
            signal_hook: None,
            interrupt_hook: None,
            warning_hook: None,
            sourced_warning_hook: None,
            audit_hook: None,
            function_watch_hook: None,
            collection_hook: None,
            task_step_hooks: None,
            context_hooks: None,
            collection_baseline: HeapStats::default(),
            collection_pending: None,
            collections_suppressed: false,
            servicing_queues: false,
            queued_collections: 0,
            gc_frame: null_mut(),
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
            deferred_switches: 0,
            native_modules: BTreeMap::new(),
            natives_initialized: BTreeSet::new(),
            native_reinit: 0,
            superseded_types: Vec::new(),
            roots: VmRoots { vm: null_mut() },
            gil: Arc::new(Gil::new(null())),
            parking: ParkingLot::default(),
            thread_exit_hooks: Vec::new(),
            module_locks: import::ModuleLocks::default(),
            threads: Threads::empty(),
        });
        vm.refresh_dispatch();
        let raw: *mut Self = &raw mut *vm;
        vm.roots.vm = raw;
        let main = vm.threads.register(main);
        vm.threads.set_active(main.as_ptr());
        vm.threads.set_main(main.as_ptr());
        let lock = Gil::new(main.as_ptr());
        lock.set_eval_breaker(&vm.rt.th.poll);
        vm.gil = Arc::new(lock);
        gil::set_current_thread_state(main.as_ptr());
        gil::set_holds_gil(true);
        // SAFETY: the main state is registered, so it stays at its address while the
        // interpreter lives.
        unsafe {
            (*main.as_ptr()).kind = ThreadKind::Main;
            gil::set_main_wait(&(*main.as_ptr()).wake);
        }
        // SAFETY: the main state is registered, so it stays at its address while the
        // interpreter lives.
        vm.exc_top
            .set(unsafe { &raw const (*main.as_ptr()).exc_bottom });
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

    /// The start-up settings read without the GIL (they never change after start-up), for a
    /// thread that must prepare before it may touch the interpreter.
    ///
    /// # Safety
    /// `vm` points to a live interpreter.
    pub const unsafe fn config_unlocked(vm: *const Self) -> VmConfig {
        // SAFETY: caller contract; the field is written only by `VmThread::new`.
        unsafe { (&raw const (*vm).config).read() }
    }

    /// The thread part of the child side of `fork()` (CPython's `PyOS_AfterFork_Child`): the
    /// forking thread becomes the main thread, the states of the threads that do not exist in
    /// the child are freed, and the GIL, the parking lot, the module import locks and the
    /// signal wake-up word start afresh. The old GIL is leaked: a thread that vanished may have
    /// held its mutex.
    pub fn after_fork_child(&mut self) {
        let current = self.threads.active();
        assert!(!current.is_null(), "fork() from a thread running Python");
        let mut state = self.threads.head();
        while !state.is_null() {
            // SAFETY: registered states are live while registered; `next` is read before the
            // state is freed.
            let next = unsafe { (*state).next };
            if state != current {
                // SAFETY: the state is registered and not active, and its OS thread does not
                // exist in the child.
                drop(unsafe { self.threads.unregister(NonNull::new_unchecked(state)) });
            }
            state = next;
        }
        // SAFETY: the active state is registered and belongs to the calling thread.
        unsafe { (*current).kind = ThreadKind::Main };
        self.threads.set_main(current);
        let lock = Gil::new(current);
        lock.set_interval_us(self.gil.interval_us());
        lock.set_eval_breaker(&self.rt.th.poll);
        core::mem::forget(replace(&mut self.gil, Arc::new(lock)));
        self.parking = ParkingLot::default();
        self.module_locks = import::ModuleLocks::default();
        self.rt.th.clear_poll(Thread::POLL_GIL);
        // SAFETY: as above.
        gil::reset_main_wait(unsafe { &(*current).wake });
        gil::set_holds_gil(true);
        if gil::take_deferred_signal() {
            self.rt.th.request_poll(Thread::POLL_SIGNAL);
        }
    }

    /// Takes a registered state that is not active out of the registry (the C API's
    /// `PyThreadState_Delete` of a detached state); the caller frees it.
    ///
    /// # Safety
    /// `state` is registered here, not active, and no OS thread runs on it.
    pub unsafe fn unregister_thread(&mut self, state: NonNull<ThreadState>) -> Box<ThreadState> {
        // SAFETY: caller contract.
        unsafe { self.threads.unregister(state) }
    }

    /// Whether the baseline tier may run: configured on and not excluded by a mode that
    /// steps, records or counts every interpreted instruction.
    pub const fn baseline_enabled(&self) -> bool {
        !matches!(self.config.baseline, Baseline::Off)
            && !self.config.step_reenter
            && matches!(self.config.record, Record::Off)
            && !self.config.cache_stats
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
    pub const fn deopt_coin(&mut self) -> bool {
        let mut x = self.deopt_rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.deopt_rng = x;
        x & 1 == 1
    }

    /// The interpreter's thread states (docs/design/threads.md §3).
    pub const fn threads(&self) -> &Threads {
        &self.threads
    }

    /// The `BASE` of the frame that started the finalizers and weak-reference callbacks
    /// running now; null when none run.
    ///
    /// CPython's `gcstate->frame`: the remote unwinder puts its `<GC>` frame there.
    pub const fn gc_frame(&self) -> *mut Value {
        self.gc_frame
    }

    /// Registers `state` with this interpreter: the collector scans it from now on, and the
    /// registry owns it.
    pub fn register_thread(&mut self, state: Box<ThreadState>) -> NonNull<ThreadState> {
        self.threads.register(state)
    }

    /// The interpreter's thread states, mutably (thread start and end).
    pub(crate) const fn threads_mut(&mut self) -> &mut Threads {
        &mut self.threads
    }

    /// The interpreter's GIL.
    pub const fn gil(&self) -> &Arc<Gil> {
        &self.gil
    }

    /// The per-module import locks.
    pub(crate) const fn module_locks_mut(&mut self) -> &mut import::ModuleLocks {
        &mut self.module_locks
    }

    /// Registers cleanup that every thread runs, under the GIL, before it ends (`_thread`
    /// clears the thread's `_local` dicts); a hook registered twice runs once.
    pub fn add_thread_exit_hook(&mut self, hook: ThreadExitHook) {
        if !self
            .thread_exit_hooks
            .iter()
            .any(|&known| ptr::fn_addr_eq(known, hook))
        {
            self.thread_exit_hooks.push(hook);
        }
    }

    /// Runs the thread exit hooks for the running thread; an exception they leave is
    /// discarded.
    pub(crate) fn run_thread_exit_hooks(&mut self) {
        let mut index = 0;
        while let Some(&hook) = self.thread_exit_hooks.get(index) {
            hook(self);
            if self.rt.is_pending() {
                self.rt.clear_exception();
            }
            index += 1;
        }
    }

    /// Takes the running thread's `state` out of the active slot and the registry, for its
    /// thread's end; the caller releases the GIL and then frees the state.
    pub fn retire_thread(&mut self, state: NonNull<ThreadState>) -> Box<ThreadState> {
        self.threads.set_active(null_mut());
        // SAFETY: the state is registered here and no longer active.
        unsafe { self.threads.unregister(state) }
    }

    /// Whether the running thread is the interpreter's main thread, where Python signal
    /// handlers run.
    pub fn is_main_thread(&self) -> bool {
        let active = self.threads.active();
        !active.is_null() && active == self.threads.main()
    }

    /// Whether thread states other than the running thread's exist.
    pub fn has_other_threads(&self) -> bool {
        self.threads.several()
    }

    /// The running thread's serial: unique in the process, never reused.
    pub fn thread_serial(&self) -> u64 {
        let active = self.threads.active();
        if active.is_null() {
            0
        } else {
            // SAFETY: a non-null active state is registered while its thread runs Python.
            unsafe { (*active).serial() }
        }
    }

    /// Whether `ident` is the `_thread.get_ident()` of a thread running this interpreter.
    pub fn is_thread_ident(&self, ident: u64) -> bool {
        self.thread_state_of(ident).is_some()
    }

    /// The registered state bound to the OS thread `ident` (`_thread.get_ident()`), if any.
    pub fn thread_state_of(&self, ident: u64) -> Option<NonNull<ThreadState>> {
        let mut state = self.threads.head();
        while !state.is_null() {
            // SAFETY: registered states are live while registered.
            unsafe {
                if (*state).ident() == ident {
                    return NonNull::new(state);
                }
                state = (*state).next;
            }
        }
        None
    }

    /// The value per-thread state `wanted` holds on the first registered thread whose
    /// per-thread state `key` holds `value` (`UNBOUND` where `wanted` is unset), if any such
    /// thread exists; `asyncio.current_task(loop)` finds the task of the thread running `loop`.
    pub fn thread_state_where(
        &self,
        key: &'static StateKey,
        value: Value,
        wanted: &'static StateKey,
    ) -> Option<Value> {
        let (Some(slot), wanted_slot) = (key.slot(), wanted.slot()) else {
            return None;
        };
        let mut state = self.threads.head();
        while !state.is_null() {
            // SAFETY: registered states are live while registered, and only the GIL holder
            // touches their tables.
            unsafe {
                let states = &(*state).states;
                if states.get(slot).copied() == Some(value) {
                    return Some(
                        wanted_slot
                            .and_then(|wanted_slot| states.get(wanted_slot).copied())
                            .unwrap_or(Value::UNBOUND),
                    );
                }
                state = (*state).next;
            }
        }
        None
    }

    /// `_thread._get_main_thread_ident()`: the ident of the main thread.
    pub fn main_thread_ident(&self) -> u64 {
        let main = self.threads.main();
        if main.is_null() {
            0
        } else {
            // SAFETY: the main state stays registered while the interpreter lives.
            unsafe { (*main).ident() }
        }
    }

    /// The running thread's dict (CPython's `PyThreadState_GetDict`), created on first use;
    /// it dies with its thread.
    pub fn thread_dict(&mut self) -> PyResult<Gc<Dict>> {
        if let Some(found) = self.existing_thread_dict() {
            return Ok(found);
        }
        let fresh = dict::new(&mut self.rt)?;
        let active = self.threads.active();
        // SAFETY: the running thread's state is registered; the dict is a root through it.
        unsafe { (*active).dict = fresh };
        Ok(Gc::<Dict>::downcast(fresh).expect("a fresh dict"))
    }

    /// The running thread's dict, if it has one.
    pub fn existing_thread_dict(&self) -> Option<Gc<Dict>> {
        let active = self.threads.active();
        if active.is_null() {
            return None;
        }
        // SAFETY: a non-null active state is registered while its thread runs Python.
        Gc::<Dict>::downcast(unsafe { (*active).dict })
    }

    /// Whether a JIT or `--record` recording is in progress: a GIL hand-off waits for its end
    /// (docs/design/threads.md §7.3).
    fn recording_now(&self) -> bool {
        self.hot.recording()
            || self.jit.is_some_and(|engine| {
                // SAFETY: a registered engine lives as long as this interpreter.
                unsafe { engine.as_ref() }.is_recording()
            })
    }

    /// The running thread is about to release the GIL while other threads exist: a
    /// recording in progress stops (docs/design/threads.md §7.3).
    fn abort_recording_for_release(&mut self) {
        if let Some(engine) = self.jit {
            // SAFETY: a registered engine lives as long as this interpreter; its methods take
            // `&self` and may be called with the interpreter borrowed (`jit_api` module docs).
            let engine = unsafe { engine.as_ref() };
            if engine.is_recording() {
                engine.abort_recording(self, "GIL released");
            }
        }
        if self.hot.recording() {
            crate::record::abort(self, "GIL released");
        }
    }

    /// Runs `blocking` with the GIL released, as CPython's `Py_BEGIN_ALLOW_THREADS` /
    /// `Py_END_ALLOW_THREADS` (docs/design/threads.md §5). `blocking` must not touch a heap
    /// object, a `Value`, the interpreter or a reference count (rule R1), and it must not
    /// allocate on the heap or raise: it returns a Rust result the caller turns into Python's.
    /// The call is a GC point and, for the caller, a call that may run any Python (rule R0).
    #[inline(never)]
    pub fn allow_threads<R: Send>(&mut self, blocking: impl FnOnce() -> R + Send) -> R {
        let floor = NativeFloor::capture();
        let vm = ptr::from_mut(self);
        // SAFETY: this thread runs the interpreter and holds its GIL; `floor` stays in this
        // frame, suspended, until `reacquire`.
        let (state, previous, gil) = unsafe { release(vm, floor.address().addr(), false) };
        let result = blocking();
        // SAFETY: `state` is this thread's registered state; `gil` is kept alive by the
        // interpreter or by this thread's own reference.
        unsafe { reacquire(vm, state, previous, gil) };
        black_box(&floor);
        result
    }

    /// Hands the GIL to a waiting thread, if any, and takes it back (a safepoint's forced
    /// switch, docs/design/threads.md §4.2).
    #[inline(never)]
    fn yield_gil(&mut self) {
        let floor = NativeFloor::capture();
        let vm = ptr::from_mut(self);
        // SAFETY: as in `allow_threads`.
        unsafe {
            let (state, previous, gil) = release(vm, floor.address().addr(), true);
            reacquire(vm, state, previous, gil);
        }
        black_box(&floor);
    }

    /// Waits, with the GIL released, until another thread wakes this one through
    /// [`Self::unpark_one`] or [`Self::unpark_all`] on `key`, until `deadline`, or, on the main
    /// thread, until a signal arrives ([`Wait::Interrupted`]: run [`Self::service_poll`]); it may
    /// also return spuriously. The caller re-checks its condition after every return.
    pub fn park(&mut self, key: Option<usize>, deadline: Option<Instant>) -> Wait {
        let state = NonNull::new(self.threads.active()).expect("a running thread state");
        // SAFETY: the running thread's state is registered while it runs; its word is atomic.
        let word: &WaitWord = unsafe { &(*state.as_ptr()).wake };
        word.set(0);
        if let Some(key) = key {
            self.parking.enqueue(key, state);
        }
        let main = self.is_main_thread();
        #[expect(
            clippy::deref_addrof,
            reason = "the raw pointer unties the reference from the `self` borrow below"
        )]
        // SAFETY: the poll word lives in the interpreter, which outlives this call; it is an
        // atomic, read without the GIL.
        let poll: &AtomicU32 = unsafe { &*(&raw const self.rt.th.poll) };
        let waited = self.allow_threads(|| {
            loop {
                // Read before the signal checks and waited on: a signal raised after the
                // checks changes the word ([`gil::wake_main`]), so the wait returns at once.
                let seen = word.get();
                if seen & gil::UNPARKED != 0 {
                    return Wait::Woken;
                }
                if main
                    && (poll.load(Ordering::Relaxed) & Thread::POLL_SIGNAL != 0
                        || gil::signal_deferred())
                {
                    return Wait::Interrupted;
                }
                if word.wait(seen, deadline) == Wait::TimedOut {
                    return Wait::TimedOut;
                }
            }
        });
        if let Some(key) = key {
            self.parking.remove(key, state);
        }
        if word.get() & gil::UNPARKED != 0 {
            Wait::Woken
        } else {
            waited
        }
    }

    /// Wakes the thread that has waited longest on `key` ([`Self::park`]); false when none
    /// waits.
    pub fn unpark_one(&mut self, key: usize) -> bool {
        let Some(waiter) = self.parking.pop(key) else {
            return false;
        };
        wake_parked(waiter);
        true
    }

    /// Wakes every thread waiting on `key`; returns how many.
    pub fn unpark_all(&mut self, key: usize) -> usize {
        let waiters = self.parking.pop_all(key);
        for &waiter in &waiters {
            wake_parked(waiter);
        }
        waiters.len()
    }

    /// Makes `incoming` the thread whose fields fill the active slot (docs/design/threads.md
    /// §3.4): the outgoing thread's fields go to its saved copies, the incoming thread's come
    /// in, the collector's own native scan reaches up to the incoming thread's stack base, the
    /// JIT engine exchanges its per-thread words and the dispatch state is recomputed. Nothing
    /// happens when `incoming` is active already.
    ///
    /// # Safety
    /// `incoming` is registered with this interpreter, and the caller is the only thread
    /// touching the interpreter (it holds the GIL); from here on it runs `incoming`'s Python,
    /// and no reference into the outgoing thread's fields is used until that thread is active
    /// again.
    pub unsafe fn switch_thread(&mut self, incoming: NonNull<ThreadState>) {
        let outgoing = self.threads.active();
        if outgoing == incoming.as_ptr() {
            return;
        }
        let mut retired = [0; 8];
        let out_words = match NonNull::new(outgoing) {
            Some(out) => {
                // SAFETY: the active state is registered and nothing else borrows it while the
                // caller holds the GIL.
                let out = unsafe { &mut *out.as_ptr() };
                self.exchange_thread_fields(out);
                let bits = self.rt.th.pending_poll() & THREAD_POLL_BITS;
                self.rt.th.clear_poll(bits);
                out.saved_poll = bits;
                &mut out.jit_words
            }
            None => &mut retired,
        };
        // SAFETY: caller contract.
        let state = unsafe { &mut *incoming.as_ptr() };
        self.exchange_thread_fields(state);
        self.rt.th.request_poll(replace(&mut state.saved_poll, 0));
        if state.kind == ThreadKind::Main && gil::take_deferred_signal() {
            self.rt.th.request_poll(Thread::POLL_SIGNAL);
        }
        if state.kind == ThreadKind::Main && crate::remote::script_pending() {
            self.rt.th.request_poll(Thread::POLL_REMOTE);
        }
        self.threads.set_active(incoming.as_ptr());
        if state.stack_base != 0 {
            self.rt.heap_mut().set_stack_base(state.stack_base);
        }
        if let Some(engine) = self.jit {
            // SAFETY: a registered engine lives as long as this interpreter.
            unsafe { engine.as_ref() }.switch_thread_words(out_words, &mut state.jit_words);
        }
        self.refresh_dispatch();
        crate::trace::after_switch_in(self);
    }

    /// The registered thread states other than the running one (each parked: only the GIL
    /// holder touches their saved fields).
    pub(crate) fn parked_thread_states(&self) -> Vec<NonNull<ThreadState>> {
        let active = self.threads.active();
        let mut parked = Vec::new();
        let mut state = self.threads.head();
        while !state.is_null() {
            if state != active {
                parked.extend(NonNull::new(state));
            }
            // SAFETY: registered states are live while registered.
            state = unsafe { (*state).next };
        }
        parked
    }

    /// Exchanges the active slot's per-thread fields with `state`'s saved copies
    /// (docs/design/threads.md §3.2).
    const fn exchange_thread_fields(&mut self, state: &mut ThreadState) {
        self.rt.th.swap_thread_part(&mut state.saved_th);
        self.rt.swap_local(&mut state.saved_rt);
        let saved = &mut state.saved_vm;
        saved.exc_top = self.exc_top.replace(saved.exc_top);
        core::mem::swap(&mut self.async_exc, &mut saved.async_exc);
        core::mem::swap(&mut self.last_annotated, &mut saved.last_annotated);
        core::mem::swap(&mut self.asyncgen_firstiter, &mut saved.asyncgen_firstiter);
        core::mem::swap(&mut self.asyncgen_finalizer, &mut saved.asyncgen_finalizer);
        core::mem::swap(&mut self.driver_native_sp, &mut saved.driver_native_sp);
        core::mem::swap(
            &mut self.recording_suspended,
            &mut saved.recording_suspended,
        );
        core::mem::swap(&mut self.jit_stepping, &mut saved.jit_stepping);
        core::mem::swap(&mut self.deopt_rng, &mut saved.deopt_rng);
        core::mem::swap(&mut self.trace, &mut saved.trace);
        core::mem::swap(
            &mut self.collections_suppressed,
            &mut saved.collections_suppressed,
        );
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
        let sink = unsafe { engine.as_ref() }.record_sink();
        let records = sink.is_some_and(|sink| !sink.follows_nested());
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
        self.baseline_allowed = !tracing && !recording;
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

    /// Loads the root unit of a code cache blob (and its nested units) as a `Code` object.
    pub fn load_blob(&mut self, blob: &compiler::cache::Blob) -> PyResult<Gc<Code>> {
        code::load_blob(self, blob)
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

    /// Installs the hook [`Self::schedule_interrupt`] calls (the `signal` module's).
    pub const fn set_interrupt_hook(&mut self, hook: Option<InterruptHook>) {
        self.interrupt_hook = hook;
    }

    /// Makes `signum`'s Python handler pending for the main thread's next poll, as if the signal
    /// arrived, without running it (`PyErr_SetInterruptEx`); ignored and default dispositions
    /// do nothing, and so does an interpreter without a `signal` module.
    pub fn schedule_interrupt(&mut self, signum: i32) -> PyResult<()> {
        match self.interrupt_hook {
            Some(hook) => hook(self, signum),
            None => Ok(()),
        }
    }

    /// Delivers `exception` (an instance) to be raised at this thread's next poll.
    pub fn request_async_exception(&mut self, exception: Value) {
        self.async_exc = exception;
        self.rt.th.request_poll(Thread::POLL_ASYNC_EXC);
    }

    /// Posts an exception to the thread whose `_thread.get_ident()` is `ident`, raised at
    /// that thread's next poll (CPython's `PyThreadState_SetAsyncExc`); false when no thread
    /// of this interpreter has that ident.
    ///
    /// A `BaseException` subclass is instantiated without arguments on the target thread;
    /// `None` withdraws a pending post; any other value makes the target raise CPython's
    /// `SystemError` `"_PyErr_SetObject: exception … is not a BaseException subclass"` instead
    /// (its text is formatted here). A thread blocked in a wait raises once the wait ends.
    /// The call may run Python (`repr`).
    pub fn post_async_exception(&mut self, ident: u64, exception: Option<Value>) -> bool {
        let pending = match exception {
            None => Value::NONE,
            Some(value) if self.is_exception_class(value) => value,
            Some(value) => {
                // A failing `repr` posts its own exception, as CPython's `%R` would raise it.
                if let Ok(text) = objects::repr::repr(&mut self.rt, value) {
                    let text = Gc::<objects::string::Str>::downcast(text)
                        .map_or_else(String::new, |text| text.to_string());
                    let _ = self.rt.raise(
                        Exc::SystemError,
                        format!(
                            "_PyErr_SetObject: exception {text} is not a BaseException subclass"
                        ),
                    );
                }
                self.rt.take_exception()
            }
        };
        // Looked up after `repr`, which may have let the target end; states not bound to an
        // OS thread yet have ident 0, which no thread has.
        let Some(state) = self.thread_state_of(ident).filter(|_| ident != 0) else {
            return false;
        };
        if state.as_ptr() == self.threads.active() {
            self.async_exc = pending;
            self.rt.th.request_poll(Thread::POLL_ASYNC_EXC);
        } else {
            // SAFETY: the state is registered and parked (not active), and only the GIL
            // holder, this thread, touches a parked state's saved fields.
            unsafe {
                (*state.as_ptr()).saved_vm.async_exc = pending;
                (*state.as_ptr()).saved_poll |= Thread::POLL_ASYNC_EXC;
            }
        }
        true
    }

    /// Whether `value` is `BaseException` or a subclass of it.
    fn is_exception_class(&self, value: Value) -> bool {
        Gc::<Type>::downcast(value).is_some_and(|class| {
            objects::mro::is_subtype(class, self.rt.ty(Exc::BaseException.builtin()))
        })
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
        let Some(slot) = key.slot() else {
            return Value::UNBOUND;
        };
        let table = if key.is_per_thread() {
            // SAFETY: the running thread's state is registered while it runs Python.
            unsafe { &(*self.threads.active()).states }
        } else {
            &self.states
        };
        table.get(slot).copied().unwrap_or(Value::UNBOUND)
    }

    /// Stores `value` as native-module state `key` on this thread (`UNBOUND` resets it). The
    /// table is a GC root. A per-thread key (`StateKey::is_per_thread`) stores it in the running
    /// thread's own table.
    pub fn set_state(&mut self, key: &'static StateKey, value: Value) {
        let slot = key.assign_slot();
        let table = if key.is_per_thread() {
            // SAFETY: the running thread's state is registered while it runs Python, and only
            // the GIL holder touches its table.
            unsafe { &mut (*self.threads.active()).states }
        } else {
            &mut self.states
        };
        if table.len() <= slot {
            table.resize(slot + 1, Value::UNBOUND);
        }
        table[slot] = value;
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

    /// Installs the function-watcher dispatcher ([`function::notify`]), or removes it.
    pub const fn set_function_watch_hook(&mut self, hook: Option<function::FunctionWatchHook>) {
        self.function_watch_hook = hook;
    }

    /// The installed function-watcher dispatcher, if any.
    #[inline(always)]
    pub const fn function_watch_hook(&self) -> Option<function::FunctionWatchHook> {
        self.function_watch_hook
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

    /// Installs `contextvars`' `Context.run` entry points (ADR 0121): a `CALL_EX` of
    /// `Context.run` of a Python function then runs it as a `CONT_CONTEXT` frame of the
    /// caller's driver.
    pub const fn set_context_hooks(&mut self, hooks: crate::frame::ContextHooks) {
        self.context_hooks = Some(hooks);
    }

    /// `contextvars`' `Context.run` entry points, once installed.
    pub const fn context_hooks(&self) -> Option<crate::frame::ContextHooks> {
        self.context_hooks
    }

    /// Installs the native asyncio's task-step protocol (`_asyncio`, ADR 0121): a
    /// `CALL_EX` of `Context.run` of a task step then resumes the coroutine in the caller's
    /// driver.
    pub const fn set_task_step_hooks(&mut self, hooks: crate::generator::TaskStepHooks) {
        self.task_step_hooks = Some(hooks);
    }

    /// The native asyncio's task-step protocol, once `_asyncio` installed it.
    pub const fn task_step_hooks(&self) -> Option<crate::generator::TaskStepHooks> {
        self.task_step_hooks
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

    /// Collects the young generation and runs the finalizers it queued, as CPython's reference
    /// counting finalizes at once what a thread state held when `PyThreadState_Clear` drops it.
    /// The collection is not reported to the collection hook (CPython collects nothing there).
    /// `floor` ([`gc::NativeFloor::address`] in the caller's frame) excludes the native frames
    /// below it, whose stale words could keep what was dropped alive; the caller holds no
    /// needed `Value` only below it.
    ///
    /// # Errors
    /// What servicing the collector's queues raises.
    pub fn finalize_dropped_young(&mut self, floor: *const u8) -> PyResult<()> {
        let suppressed = self.collections_suppressed;
        self.collections_suppressed = true;
        self.rt.heap_mut().collect_young_with_native_floor(floor);
        if self.collection_hook.is_some() {
            self.collection_baseline = *self.rt.heap().stats();
        }
        self.collections_suppressed = suppressed;
        self.service_collector_queues()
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
    /// ([`crate::registry`]), except while a native module is initialized again
    /// ([`Self::init_native`]), which keeps the earlier type. Install functions call it once
    /// per type.
    pub fn register_type(&mut self, key: &'static TypeKey, ty: Gc<Type>) {
        let slot = key.assign_slot();
        if self.types.len() <= slot {
            self.types.resize(slot + 1, Value::NONE);
        }
        let earlier = self.types[slot];
        let value = ty.value(&self.rt);
        if self.native_reinit > 0 && !earlier.is_none() && earlier != value {
            // A module initialized again keeps the types its natives recognise older objects
            // by; `init_native` puts the kept type where the module exposes the new one.
            self.superseded_types.extend([value, earlier]);
            return;
        }
        self.types[slot] = value;
    }

    /// Runs the initializer of the native module `name` (a multi-phase `create_builtin`).
    ///
    /// The first run in this interpreter registers its types. A later run (the module was
    /// deleted from `sys.modules` and imported again) makes a fresh module object with fresh
    /// module state, as CPython's multi-phase initialization does, but every type it
    /// registers under a [`TypeKey`] that is already registered keeps the earlier type, in
    /// the registry and in the new module's namespace: natives recognise their objects by
    /// registered type (`_thread`'s `RLock`, itertools, `_io`, …), so objects made before the
    /// re-import keep working with the new module and the old one (ADR 0115).
    ///
    /// # Errors
    /// What the initializer raises.
    pub fn init_native(&mut self, name: &str, init: NativeInit) -> PyResult<Value> {
        if !self.natives_initialized.contains(name) {
            let module = init(self)?;
            if let Some((&key, _)) = self.native_modules.get_key_value(name) {
                self.natives_initialized.insert(key);
            }
            return Ok(module);
        }
        let mark = self.superseded_types.len();
        self.native_reinit += 1;
        let result = init(self);
        self.native_reinit -= 1;
        let adopted =
            result.and_then(|module| self.adopt_kept_types(module, mark).map(|()| module));
        self.superseded_types.truncate(mark);
        adopted
    }

    /// Replaces, in the namespace of `module`, every type superseded since `mark` (see
    /// [`Self::init_native`]) with the registered type kept in its place.
    fn adopt_kept_types(&mut self, module: Value, mark: usize) -> PyResult<()> {
        let Some(module) = Gc::<module::Module>::downcast(module) else {
            return Ok(());
        };
        let namespace = module::namespace(module);
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
            let kept = self.superseded_types[mark..]
                .as_chunks::<2>()
                .0
                .iter()
                .find(|pair| pair[0] == value)
                .map(|pair| pair[1]);
            if let Some(kept) = kept {
                // Overwriting an existing key leaves the entry order and the cursor intact.
                dict::setitem(&mut self.rt, namespace, key, kept)?;
            }
        }
        Ok(())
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
        self.queued_collections = 0;
        self.gc_frame = self.rt.th.base;
        self.rt.service_weakref_callbacks();
        while let Some(object) = self.rt.heap_mut().pop_finalizer() {
            // The popped object stays alive through this local (conservative stack scan).
            let value = Value::heap(Kind::Obj, object.as_ptr());
            if let Some(function) = Gc::<function::Function>::downcast(value) {
                function::notify(
                    self,
                    function::FunctionEvent::Destroy,
                    function,
                    Value::UNBOUND,
                );
            } else if let Some(generator) = generator::AnyGen::downcast(value) {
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
        self.gc_frame = null_mut();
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
    /// `_PyGC_CollectNoFail` at shutdown): a full collection and its queues, then every
    /// registered object not finalized yet (suspended generators inside try/with, coroutines
    /// never awaited, objects with `__del__`, …) in registration order, and the queues again.
    ///
    /// As CPython's `finalize_modules`, in two stages: first everything `sys` and `builtins`
    /// do not reach, objects bound to module globals in import and global-name order
    /// ([`Self::exit_order`]); then, with `sys.stdout` and `sys.stderr` gone (CPython has
    /// cleared `sys` by then, so what those finalizers print is lost), the rest.
    ///
    /// With the C API bound, the collection repeats (at most 16 passes) while a pass released C
    /// objects or ran finalizers, either of which may have dropped the last reference a C
    /// object held. Without it nothing a finalizer drops needs a collection to be finalized:
    /// the registered objects left are queued after the pass.
    pub fn finalize_at_exit(&mut self) {
        if self.rt.is_pending() {
            self.rt.clear_exception();
        }
        // As `gc.collect()`'s fixpoint: a chain of C references held by dying C objects (a view
        // holding its base) is released one level per pass.
        for _ in 0..16 {
            let queued = self.rt.heap().stats().finalizers_queued;
            let releases = self.rt.capi_releases();
            self.rt.collect();
            let _ = self.service_collector_queues();
            let freed_more = self.rt.heap().stats().finalizers_queued != queued
                || self.rt.capi_releases() != releases;
            if !(freed_more && self.rt.capi_hooks().is_some()) {
                break;
            }
        }
        let order = self.exit_order();
        let staged = !order.roots.is_empty();
        self.rt
            .heap_mut()
            .queue_exit_finalizers(&order.first, &order.roots, &order.fence);
        let _ = self.service_collector_queues();
        if staged {
            self.flush_std_streams();
            self.drop_sys_streams();
        }
        self.rt.heap_mut().queue_all_finalizers();
        let _ = self.service_collector_queues();
    }

    /// The first exit stage's order ([`gc::Heap::queue_exit_finalizers`]): the objects bound
    /// to the globals of the modules in `sys.modules` (but `sys` and `builtins`), in import
    /// order and then global-name order, as CPython's collection of the module dicts drops
    /// them; the `sys` and `builtins` dicts as roots; and as fence `sys.modules`, the `sys`
    /// entries CPython clears before (`finalize_modules_delete_special`) and `builtins._`.
    /// Allocates nothing on the Python heap.
    fn exit_order(&self) -> ExitOrder {
        let mut order = ExitOrder::default();
        let sys = Gc::<module::Module>::downcast(self.sys_module).map(module::namespace);
        let builtins = Gc::<Dict>::downcast(self.builtins);
        if let Some(modules) = Gc::<Dict>::downcast(self.modules) {
            order.fence.push(modules.header_ptr());
            let mut cursor = 0;
            while let Some((_, value)) = dict::next_item(modules, &mut cursor) {
                let Some(namespace) = Gc::<module::Module>::downcast(value).map(module::namespace)
                else {
                    continue;
                };
                if Some(namespace) == sys || Some(namespace) == builtins {
                    continue;
                }
                let mut at = 0;
                while let Some((_, global)) = dict::next_item(namespace, &mut at) {
                    order.first.extend(object_of(global));
                }
            }
        }
        for (namespace, cleared) in [(sys, SYS_CLEARED_FIRST), (builtins, BUILTINS_CLEARED_FIRST)] {
            let Some(namespace) = namespace else {
                continue;
            };
            order.roots.push(namespace.header_ptr());
            let mut cursor = 0;
            while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
                let Some(key) = Gc::<Str>::downcast(key) else {
                    continue;
                };
                if string::narrow_units(&key).is_some_and(|name| cleared.contains(&name)) {
                    order.fence.extend(object_of(value));
                }
            }
        }
        order
    }

    /// Sets `sys.stdout` and `sys.stderr` to `None` for the last exit stage: `print` then
    /// writes nothing and the default unraisable hook stays silent, as in CPython once its
    /// shutdown cleared `sys`.
    fn drop_sys_streams(&mut self) {
        let Some(sys) = Gc::<module::Module>::downcast(self.sys_module).map(module::namespace)
        else {
            return;
        };
        for name in ["stdout", "stderr"] {
            let stored = intern::intern_static(&mut self.rt, name)
                .and_then(|key| dict::setitem(&mut self.rt, sys, key, Value::NONE));
            if stored.is_err() {
                self.rt.clear_exception();
            }
        }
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
        // collection run here may raise them again. `POLL_REMOTE` waits for an eval-breaker
        // check ([`Self::service_eval_breaker`]).
        self.rt.th.clear_poll(
            bits & !(Thread::POLL_WEAKREF | Thread::POLL_COLLECTED | Thread::POLL_REMOTE),
        );
        if bits & Thread::POLL_GC != 0 {
            self.rt.collect();
        }
        // No collector-driven Python (finalizers, weak-reference callbacks, `gc.callbacks`)
        // and no signal handler runs in the middle of a JIT recording: when it would run
        // depends on the allocator's schedule or the OS, and the recorder would see its code,
        // so the JIT's decisions would too (docs/contracts/jit.md §10.5 "Determinism"). It
        // runs at the first poll after the recording, put off at most as long as a forced
        // switch ([`MAX_DEFERRED_SWITCHES`]).
        let recording = self.recording_now();
        if !recording {
            self.deferred_switches = 0;
        }
        let held = if recording && self.deferred_switches < MAX_DEFERRED_SWITCHES {
            (self.rt.th.pending_poll() & (Thread::POLL_WEAKREF | Thread::POLL_COLLECTED))
                | (bits & Thread::POLL_SIGNAL)
        } else {
            0
        };
        if held != 0 {
            self.deferred_switches += 1;
        }
        if held & Thread::POLL_SIGNAL != 0 {
            self.rt.th.request_poll(Thread::POLL_SIGNAL);
        }
        if held & Thread::POLL_WEAKREF == 0 && self.rt.th.pending_poll() & Thread::POLL_WEAKREF != 0
        {
            // While `gc.disable()` is in effect no collector-driven Python code runs from a
            // poll, as in CPython where only collections run callbacks then:
            // `weakref.finalize._exitfunc` disables gc so callbacks cannot change its registry
            // while it iterates; queued work runs at `gc.enable()` (which re-raises the poll),
            // `gc.collect()` and exit. An activation already draining the queues (perhaps on
            // a thread parked inside a finalizer) drains what was queued since.
            if self.rt.heap().automatic_collection() && !self.servicing_queues {
                self.service_collector_queues()?;
            } else {
                self.queued_collections = 0;
                self.rt.th.clear_poll(Thread::POLL_WEAKREF);
            }
        }
        if held & Thread::POLL_COLLECTED == 0
            && self.rt.th.pending_poll() & Thread::POLL_COLLECTED != 0
        {
            self.rt.th.clear_poll(Thread::POLL_COLLECTED);
            self.deliver_collections();
        }
        if bits & Thread::POLL_SIGNAL != 0
            && held & Thread::POLL_SIGNAL == 0
            && let Some(hook) = self.signal_hook
        {
            if self.is_main_thread() {
                hook(self)?;
            } else {
                // Python signal handlers run on the main thread only: hand it the GIL.
                gil::defer_signal();
                self.yield_gil();
            }
        }
        let stress = self.config.thread_stress.is_some() && self.threads.several();
        if bits & Thread::POLL_GIL != 0 || stress {
            if self.recording_now() && self.deferred_switches < MAX_DEFERRED_SWITCHES {
                // A recording never spans a hand-off: switch at the first poll after it. A
                // recording suspended in an outer activation may never end (its callee loops
                // forever), so after a bounded number of polls the release aborts it.
                self.deferred_switches += 1;
                self.rt.th.request_poll(Thread::POLL_GIL);
            } else {
                self.deferred_switches = 0;
                self.yield_gil();
                if stress {
                    self.rt.th.request_poll(Thread::POLL_GIL);
                }
            }
        }
        if bits & Thread::POLL_ASYNC_EXC != 0 {
            let exception = replace(&mut self.async_exc, Value::NONE);
            if let Some(class) = Gc::<Type>::downcast(exception) {
                // Posted by `post_async_exception`: instantiated here, without arguments.
                return Err(self.rt.raise_class(class, objects::ErrArg::Empty));
            }
            if !exception.is_none() {
                return Err(self.rt.raise_value(exception));
            }
        }
        Ok(())
    }

    /// Services the poll bits at an eval-breaker check: [`Self::service_poll`], then the
    /// `sys.remote_exec` script posted for the main thread ([`Thread::POLL_REMOTE`]).
    ///
    /// CPython runs remote debugger scripts from its eval breaker only, never from
    /// `PyErr_CheckSignals`, so natives that check for signals call `service_poll` alone. As
    /// signal handlers, the script waits for the end of a JIT recording (bounded by
    /// [`MAX_DEFERRED_SWITCHES`]); another thread leaves it to the main thread, whose
    /// switch-in raises the bit again ([`Self::switch_thread`]).
    ///
    /// # Errors
    /// What [`Self::service_poll`] raises.
    pub fn service_eval_breaker(&mut self) -> PyResult<()> {
        self.service_poll()?;
        if self.rt.th.pending_poll() & Thread::POLL_REMOTE == 0 {
            return Ok(());
        }
        if self.recording_now() && self.deferred_switches < MAX_DEFERRED_SWITCHES {
            self.deferred_switches += 1;
            return Ok(());
        }
        self.rt.th.clear_poll(Thread::POLL_REMOTE);
        if self.is_main_thread() {
            crate::remote::run_pending_script(self);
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
        self.gil.retire();
        let main = self.threads.main();
        if !main.is_null() {
            // SAFETY: the main state stays registered until `threads` drops, after this.
            gil::clear_main_wait(unsafe { &(*main).wake });
            if gil::current_thread_state() == main {
                gil::set_current_thread_state(null_mut());
                gil::set_holds_gil(false);
            }
        }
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

/// The `sys` entries CPython's shutdown clears before it collects the module dicts
/// (`finalize_modules_delete_special`, and `sys.modules` itself is fenced separately).
const SYS_CLEARED_FIRST: &[&[u8]] = &[
    b"path",
    b"argv",
    b"ps1",
    b"ps2",
    b"last_exc",
    b"last_type",
    b"last_value",
    b"last_traceback",
    b"__interactivehook__",
    b"meta_path",
    b"path_hooks",
    b"path_importer_cache",
];

/// The `builtins` entry CPython's shutdown clears first (`builtins._`).
const BUILTINS_CLEARED_FIRST: &[&[u8]] = &[b"_"];

/// What [`VmThread::exit_order`] gives the collector.
#[derive(Default)]
struct ExitOrder {
    /// Objects bound to module globals, in teardown order.
    first: Vec<NonNull<GcHeader>>,
    /// The `sys` and `builtins` dicts.
    roots: Vec<NonNull<GcHeader>>,
    /// Objects the walk from `roots` does not enter.
    fence: Vec<NonNull<GcHeader>>,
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
            // Each part names itself to the verifier's search for a bad root (`frame` labels
            // every frame it walks).
            roots.label(|_| {
                "the runtime (pending exception, rooted native ranges, types, names, interned \
                 strings, constants, weak callbacks, method cache, C API)"
                    .to_owned()
            });
            // SAFETY (engine): a registered engine lives as long as this interpreter; its
            // methods take `&self` (`jit_api` module docs).
            let margin = (*vm).jit.map_or(0, |engine| engine.as_ref().stack_margin());
            frame::report_stack(&raw mut (*vm).rt.th, roots, margin);
            report_parked_threads(vm, roots, margin);
            roots.value((*vm).builtins);
            roots.value((*vm).modules);
            roots.value((*vm).sys_module);
            roots.value((*vm).async_exc);
            roots.value((*vm).last_annotated);
            roots.value((*vm).asyncgen_firstiter);
            roots.value((*vm).asyncgen_finalizer);
            roots.values(&(*vm).types);
            roots.values(&(*vm).superseded_types);
            roots.values(&(*vm).states);
            roots.values(&(*vm).intrinsics);
            roots.values(&(*vm).common);
            roots.label(|_| {
                "an interpreter field (modules, types, states, common values)".to_owned()
            });
            if let Some(engine) = (*vm).jit {
                // `gc.collect()` brackets its collection with suppressed notifications.
                engine
                    .as_ref()
                    .report_roots(roots, (*vm).collections_suppressed);
                roots.label(|_| "the JIT engine".to_owned());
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
            // JIT trace code does not leave for `POLL_WEAKREF` (docs/contracts/jit.md §10.5
            // "Determinism"): work it still waits for at the end of a further collection is
            // due everywhere.
            if (*vm).rt.th.pending_poll() & Thread::POLL_WEAKREF != 0 {
                let waited = (*vm).queued_collections.saturating_add(1);
                (*vm).queued_collections = waited;
                if waited >= QUEUES_DUE_COLLECTIONS {
                    (*vm).rt.th.request_poll(Thread::POLL_QUEUES_DUE);
                }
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

    fn sweep_after_finalizers(&mut self, liveness: &Liveness<'_>) {
        // SAFETY: as in `report`; the C API's binding sweep neither allocates on the heap
        // nor runs Python.
        unsafe { Rt::sweep_after_finalizers(&raw mut (*self.vm).rt, liveness) };
    }
}

/// The first half of a release point (docs/design/threads.md §5.1): stops a recording when
/// other threads exist, publishes `floor` as the running thread's parked range and releases
/// the GIL (`forced`, or under `--thread-stress`: until a waiting thread took it). Returns the
/// running state, the range `floor` replaced and the GIL for [`reacquire`].
///
/// Taking the interpreter as a raw pointer and staying out of line makes the compiler assume
/// every interpreter field may have changed by the time [`reacquire`] returns (rule R6).
///
/// # Safety
/// `vm` is the interpreter the calling thread runs and holds the GIL of; `floor` is the
/// address of a `NativeFloor` in a frame that stays suspended until [`reacquire`].
#[inline(never)]
unsafe fn release(
    vm: *mut VmThread,
    floor: usize,
    forced: bool,
) -> (NonNull<ThreadState>, usize, *const Gil) {
    // SAFETY: caller contract.
    let vm = unsafe { &mut *vm };
    let state = NonNull::new(vm.threads.active()).expect("a running thread state");
    let others = vm.threads.several();
    if others {
        vm.abort_recording_for_release();
    }
    let forced = forced || (others && vm.config.thread_stress.is_some());
    // SAFETY: the running thread's state is registered; only its own thread writes
    // `park_low`, and collections read it only while the thread is parked.
    let previous = unsafe { replace(&mut (*state.as_ptr()).park_low, floor) };
    let gil = Arc::as_ptr(&vm.gil);
    // SAFETY: the interpreter owns the GIL, and every other thread keeps its own reference,
    // so it outlives this thread's use.
    unsafe { (*gil).release(state.as_ptr(), forced) };
    (state, previous, gil)
}

/// The second half of a release point: re-takes the GIL, installs the running thread in the
/// active slot again and restores the parked range [`release`] replaced.
///
/// # Safety
/// The arguments are what [`release`] returned on this thread, for the same `vm`.
#[inline(never)]
unsafe fn reacquire(
    vm: *mut VmThread,
    state: NonNull<ThreadState>,
    previous: usize,
    gil: *const Gil,
) {
    // SAFETY: caller contract; once the GIL is held, this thread alone touches the interpreter
    // and its registered state.
    unsafe {
        (*gil).take(state.as_ptr());
        (*vm).switch_thread(state);
        (*state.as_ptr()).park_low = previous;
    }
}

/// A GIL released by [`VmThread::detach`], to be taken back by [`VmThread::attach`] on the same
/// OS thread.
#[derive(Debug)]
pub struct Detached {
    /// The running thread's state when it released the GIL.
    state: NonNull<ThreadState>,
    /// The parked range the release replaced.
    previous: usize,
    /// The interpreter's GIL.
    gil: *const Gil,
}

impl Detached {
    /// The thread state that released the GIL.
    pub const fn state(&self) -> NonNull<ThreadState> {
        self.state
    }
}

impl VmThread {
    /// The first half of a release point that C code splits across two calls
    /// (`PyEval_SaveThread`): [`release`] as a public entry, never forced.
    ///
    /// # Safety
    /// As [`release`]: `vm` is the interpreter the calling thread runs and holds the GIL of;
    /// `floor` is 0 or the address of a `NativeFloor` in a frame that stays suspended until
    /// [`Self::attach`]; the caller touches no interpreter state until then.
    #[inline(never)]
    pub unsafe fn detach(vm: *mut Self, floor: usize) -> Detached {
        // SAFETY: caller contract.
        let (state, previous, gil) = unsafe { release(vm, floor, false) };
        Detached {
            state,
            previous,
            gil,
        }
    }

    /// The second half (`PyEval_RestoreThread`): takes the GIL back for the state that
    /// [`Self::detach`] released and makes it active again.
    ///
    /// # Safety
    /// `detached` came from [`Self::detach`] on this OS thread for the same `vm`.
    #[inline(never)]
    pub unsafe fn attach(vm: *mut Self, detached: Detached) {
        // SAFETY: caller contract.
        unsafe { reacquire(vm, detached.state, detached.previous, detached.gil) };
    }
}

/// Wakes the parked thread of `waiter`: sets its wait word and wakes it.
fn wake_parked(waiter: NonNull<ThreadState>) {
    // SAFETY: a parked state stays registered until its thread resumes, which needs the GIL
    // that the caller holds.
    let word = unsafe { &(*waiter.as_ptr()).wake };
    word.set(gil::UNPARKED);
    word.wake_one();
}

/// Reports what the thread states hold (docs/design/threads.md §6.2): every state's bottom
/// handled-exception entry and, for each parked state, its saved runtime part, its value stack,
/// its saved VM fields and the native-stack range it published. The active state's fields are
/// in the interpreter and reported with it.
///
/// # Safety
/// `vm` is live and collecting; its registered states are live, and no parked thread touches
/// its state until it takes the GIL back.
unsafe fn report_parked_threads(vm: *mut VmThread, roots: &mut Roots<'_>, margin: usize) {
    // SAFETY: caller contract.
    let threads = unsafe { &(*vm).threads };
    let active = threads.active();
    let mut state = threads.head();
    while !state.is_null() {
        // SAFETY: registered states are live and not otherwise accessed during the collection
        // (caller contract); a parked thread's published range lies on its suspended stack.
        unsafe {
            (*state).report_own(roots);
            roots.label(|_| format!("thread state {state:p}"));
            if state != active {
                Rt::report_thread_roots(
                    &raw const (*state).saved_rt,
                    &raw const (*state).saved_th,
                    roots,
                );
                roots.label(|_| format!("parked thread {state:p}'s runtime part"));
                frame::report_stack(&raw mut (*state).saved_th, roots, margin);
                (*state).saved_vm.report(roots);
                roots.label(|_| format!("parked thread {state:p}'s saved interpreter fields"));
                let low = (*state).park_low;
                if low != 0 {
                    roots.conservative(low..(*state).stack_base);
                }
            }
            state = (*state).next;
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

/// The runtime's import hook (`Rt::import_module`): [`import::import_module`].
fn import_hook(rt: &mut Rt, name: Value) -> PyResult<Value> {
    // SAFETY: the hook is installed only on runtimes that `VmThread::new` embeds.
    let vm = unsafe { VmThread::from_rt(rt) };
    import::import_module(vm, name)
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
