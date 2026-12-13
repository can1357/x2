//! [`VmThread`]: the per-thread interpreter state, its start-up (objects-api §2.2), its GC
//! roots, the handled-exception stack and the call hook.
//!
//! **Context links.** The [`abi::Thread`] that handlers receive links to its [`Rt`] and
//! [`VmThread`]. A slow path borrows through one of these links, never both at once.
//!
//! **Never moves.** [`Interpreter::new`] places the shared state and main thread block;
//! each registered [`crate::threads::ThreadState`] owns its context and stack mapping.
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

use core::cell::{Cell, UnsafeCell};
use core::fmt;
use core::hint::{black_box, cold_path, likely, unlikely};
use core::mem::{offset_of, replace};
use core::num::NonZeroU64;
use core::ptr::{self, NonNull, null, null_mut};
use core::sync::atomic::{AtomicU32, Ordering};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::io::{self, Write};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

#[cfg(not(target_family = "wasm"))]
use abi::Entry;
use abi::{CommonConst, GcHeader, Kind, Thread, Value};
use compiler::{CodeFlags, CodeUnit, Intrinsic};
use gc::{HeapConfig, HeapError, HeapStats, Liveness, NativeFloor, RootSource, Roots};
use objects::dict::{self, Dict};
use objects::layout::object_of;
use objects::runtime::RtShared;
use objects::slots::{self, Change};
use objects::string::{self, Str};
use objects::{
    BuiltinType, Exc, Gc, Hooks, MethodDef, PyResult, Raised, Rt, RtConfig, Type, call, descr,
    finalize, intern,
};

use crate::call::call_python;
use crate::code::{self, Code};
use crate::cpu_profile::Charge;
#[cfg(not(target_family = "wasm"))]
use crate::dispatch::{COUNTING, RECORDING, STEPPING, STRESS, THREADED, TRACING, profiled_entry};
use crate::dispatch::{COUNT, DEOPT, PLAIN, RECORD, match_key};
use crate::frame;
use crate::gil::{self, Gil, Wait, WaitWord};
use crate::hot::{DEFAULT_HOT_FUNC, DEFAULT_HOT_LOOP, HotState};
use crate::jit_api::{JitEngine, JitLocal};
use crate::native::{NativeInit, NativeModule};
use crate::program::ProfileOptions;
use crate::quicken::CacheStats;
use crate::registry::{StateKey, TypeKey};
use crate::stack::STACK_BYTES;
use crate::threads::{
    ParkingLot, StopKind, StopSignal, ThreadKind, ThreadReaders, ThreadState, Threads, VmLocal,
};
use crate::{cell, function, generator, import, module, traceback};

mod image;

/// Which driver runs bytecode (D1).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Driver {
    /// One `extern "rust-preserve-none"` handler per opcode, chained with `become`.
    #[cfg(not(target_family = "wasm"))]
    #[default]
    Threaded,
    /// The `loop { match }` driver: the oracle and the debugger-friendly one.
    #[cfg_attr(target_family = "wasm", default)]
    Match,
}

/// Inline-cache quickening mode .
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
    /// `--jit-perf=vtune`, the default when [`VTUNE_COLLECTOR`] is set: each region reported
    /// to VTune's JIT profiling collector, with line tables into per-trace IR listings.
    Vtune,
}

/// The variable naming VTune's JIT profiling collector library, which VTune sets in the
/// processes it launches; the command line defaults to [`JitPerf::Vtune`] when it is set.
pub const VTUNE_COLLECTOR: &str = "INTEL_JIT_PROFILER64";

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
    /// `--gc-at=N`: replace normal pacing with one full collection before allocation N.
    pub gc_at: Option<NonZeroU64>,
    /// `--gc-verify`: verify the heap around every collection step (gc.md (e)); panics on
    /// the first error.
    pub gc_verify: bool,
    /// `--js-keep-dead-locals`: retain even dead fixed locals in JavaScript frames.
    pub js_keep_dead_locals: bool,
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
    /// `--jit-perf[=jitdump|map|vtune]`: profiler hooks ([`JitPerf`]).
    pub jit_perf: JitPerf,
    /// `--jit-hotloop=N`: taken back edges of one loop header before the JIT records it
    /// (with `jit`; replaces `hot_loop`).
    pub jit_hotloop: u16,
    /// The thresholds the command line gave explicitly, which every language's warmup keeps
    /// ([`Self::warm_up_for`]).
    pub warmup: TraceWarmup,
    /// `--jit-maxmcode=N` (MiB on the command line): the machine-code limit in bytes.
    pub jit_maxmcode: usize,
    /// `--baseline=off|on|always`: the baseline tier ([`Baseline`]); forced off by
    /// `--step-reenter`, `--record` and `--cache-stats`. Off in [`VmConfig::default`], on by
    /// default on the command line ([`crate::program::TIERS_BY_DEFAULT`]).
    pub baseline: Baseline,
    /// `--baseline-hotfunc=N`: entries of a code object before the tier compiles it.
    pub baseline_hotfunc: Option<u16>,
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

/// Thresholds given explicitly (`--jit-hotloop=N`, `--hot-func=N`): they override the
/// target language's tiered warmup ([`VmConfig::warm_up_for`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TraceWarmup {
    /// `--jit-hotloop=N`.
    pub loop_edges: Option<u16>,
    /// `--hot-func=N`.
    pub calls: Option<u16>,
}

/// The tiered JavaScript warmup's loop threshold: back edges before tracing a loop.
pub const JS_JIT_HOTLOOP: u16 = 256;
/// The tiered JavaScript warmup's entry threshold: calls before recording an entry.
pub const JS_HOT_FUNC: u16 = 12000;
/// The tiered JavaScript warmup's baseline threshold: calls before the baseline floor.
pub const JS_BASELINE_HOTFUNC: u16 = 512;

impl VmConfig {
    /// Sets the thresholds for a program in JavaScript or TypeScript (`js`) or Python: with
    /// both tiers on (`--jit=on --baseline=on`), JavaScript waits for [`JS_JIT_HOTLOOP`]
    /// back edges, [`JS_HOT_FUNC`] calls and [`JS_BASELINE_HOTFUNC`] calls (unless
    /// `--baseline-hotfunc` was given). The explicit thresholds ([`Self::warmup`]) apply last.
    /// `x2 FILE` calls it for its target, and `_x2.run_js_main` before a JavaScript main,
    /// so that a JavaScript program run inside another process warms up as it does alone.
    pub fn warm_up_for(&mut self, js: bool) {
        if js && self.jit && self.baseline == Baseline::On {
            self.jit_hotloop = JS_JIT_HOTLOOP;
            self.hot_func = JS_HOT_FUNC;
            self.baseline_hotfunc.get_or_insert(JS_BASELINE_HOTFUNC);
        }
        if let Some(edges) = self.warmup.loop_edges {
            self.jit_hotloop = edges;
        }
        if let Some(calls) = self.warmup.calls {
            self.hot_func = calls;
        }
    }
}

/// [`VmConfig::thread_stack_bytes`]'s default: 16 MiB.
pub const THREAD_STACK_BYTES: usize = 16 << 20;

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            driver: Driver::default(),
            step_reenter: false,
            gc_stress: false,
            gc_at: None,
            gc_verify: false,
            js_keep_dead_locals: false,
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
            warmup: TraceWarmup::default(),
            jit_maxmcode: DEFAULT_JIT_MAXMCODE,
            baseline: Baseline::Off,
            baseline_hotfunc: None,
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
    /// A heap image could not be restored (ADR 0213): it is corrupt or does not fit; why.
    Image(String),
    /// A heap image no longer stands for this start-up (ADR 0213): another build or start-up
    /// wrote it, or a file the start-up read changed since; why.
    ImageStale(String),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stack(error) => write!(f, "cannot map the value stack: {error}"),
            Self::Heap(error) => write!(f, "cannot create the heap: {error}"),
            Self::Bootstrap(exception) => write!(f, "bootstrap raised {exception}"),
            Self::Image(reason) => write!(f, "cannot restore the heap image: {reason}"),
            Self::ImageStale(reason) => write!(f, "the heap image is stale: {reason}"),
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

    /// The entry of the fresh heap object `owner`: no handled exception, unlinked.
    pub(crate) const fn owned(owner: NonNull<GcHeader>) -> Self {
        Self {
            value: Cell::new(Value::NONE),
            previous: Cell::new(null()),
            owner: Cell::new(owner.as_ptr()),
        }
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
const INTRINSICS: usize = compiler::cache::INTRINSICS.len();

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

/// One interpreter: its heap, globals, GIL, shared engine and registered thread blocks.
#[repr(C)]
pub struct Interpreter {
    /// Shared object state; Thread's interpreter link also addresses this prefix.
    rt: UnsafeCell<RtShared>,
    recursion_limit: u32,
    pending_shared_poll: u32,
    /// Start-up settings and the live JIT loop threshold.
    config: VmConfig,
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
    /// Whether an actual Python or C audit callback was registered.
    audit_callbacks: bool,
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
    /// Recognizes the streams the I/O layer protects for shutdown, whose finalizers do not
    /// need collection at exit.
    rooted_stdio: Option<fn(&VmThread, Value) -> bool>,
    /// Recognizes weak-reference callbacks that only prune runtime containers, which do not
    /// need collection at exit ([`VmThread::set_quiet_weak_callback_check`]).
    quiet_weak_callback: Option<fn(Value) -> bool>,
    /// Next `Function.version`; 0 once exhausted.
    next_function_version: u32,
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
    /// Native `internal:` JavaScript namespace initializers (Rust only).
    pub(crate) js_internal_modules: BTreeMap<&'static str, crate::native::NativeInit>,
    /// Native library modules by module name ([`crate::import::register_port`]; Rust only).
    pub(crate) library_ports: BTreeMap<&'static str, &'static crate::import::LibraryPort>,
    /// The native modules whose initializer has run in this interpreter
    /// ([`Self::init_native`]).
    natives_initialized: BTreeSet<&'static str>,
    /// Nonzero while a native initializer runs again ([`Self::init_native`]): a type
    /// registration then keeps the earlier type.
    native_reinit: u32,
    /// Pairs `[new, kept]` of the types a repeated initialization registered and the earlier
    /// ones kept in their place, flattened; a root until the initialization ends.
    superseded_types: Vec<Value>,
    /// Module- and class-scope name lookups (`LOAD_NAME`/`STORE_NAME`), direct-mapped by
    /// name; see [`NameSlot`].
    pub(crate) name_cache: [Cell<NameSlot>; NAME_SLOTS],
    /// Last ordinary JS inline field read without a bytecode-site cache; guarded by type version.
    pub(crate) js_field: Cell<NameSlot>,
    /// Own data slots of versioned ordinary JS dictionaries, shared by all named reads.
    pub(crate) js_named: core::cell::OnceCell<Box<[Cell<NameSlot>]>>,
    /// The keys version of the globals a function was last made with and the entry index of
    /// their `__name__` (`function::new`); version 0 proves nothing.
    pub(crate) function_module: Cell<(u32, u32)>,
    /// Versioned proof of the inner protocol of a fresh, dense JS array binding.
    pub(crate) js_array_binding: Cell<crate::js_runtime::ArrayBindingGuard>,
    /// Per native iterator family (`NativeKind` order), the prototype's keys version and
    /// the entry index of its builtin `next`; version 0 proves nothing.
    pub(crate) js_native_next: [Cell<(u32, u32)>; 5],
    /// Per native iterator family, the keys versions of its prototype and of
    /// `%IteratorPrototype%` and the entry index of the latter's builtin `@@iterator`
    /// ([`NativeKind::iterates_itself`](crate::js_runtime)); version 0 proves nothing.
    pub(crate) js_native_self: [Cell<(u32, u32, u32)>; 5],
    /// Ordinary ArraySpeciesCreate proof for native array methods.
    pub(crate) js_array_species: Cell<crate::js_runtime::ArraySpeciesGuard>,
    /// Array/Object prototype layouts known not to intercept unshift's new tail slots.
    pub(crate) js_front_chain: Cell<(u32, u32)>,
    /// Weak class-prototype values for ordinary `instanceof`, guarded by the unique
    /// live class version and the keys versions of Function.prototype and Object.prototype.
    pub(crate) js_instance_targets: [Cell<Option<((u32, u32, u32), Value)>>; 4],
    /// `value instanceof class` answers that the two types alone decide, as (class version,
    /// version of the value's type, answer). An entry is read only under the class's
    /// [`Self::js_instance_targets`] proof.
    pub(crate) js_instance_answers: [Cell<(u32, u32, bool)>; 4],
    /// Last compact source layout whose keys the given Object.prototype version
    /// permits assigning as ordinary own properties.
    pub(crate) js_assign_layout: Cell<(u16, u32)>,
    /// Versions of the exception types a JS `catch` clause receives as they are: neither a
    /// wrapped thrown value nor an exception JS code must let through.
    pub(crate) js_caught_types: [Cell<u32>; 4],
    /// Versions of the exception classes `new` was asked to build, each with whether it only
    /// fills the prepared key layout (`js_runtime::new_plain_error`).
    pub(crate) js_error_classes: [Cell<(u32, bool)>; 8],
    /// Versions of the exception classes whose `args` is `BaseException`'s, which
    /// `super(message)` of a class extending `Error` fills directly
    /// (`js_runtime::globals::inherits_plain_args`).
    pub(crate) js_plain_args: [Cell<u32>; 4],
    /// The installed `Promise` as the promise operations compare against it.
    pub(crate) js_promise: crate::js_runtime::PromiseRealm,
    /// `Error.stackTraceLimit` as a plain number, with the version of `Error` it was read at.
    pub(crate) js_stack_limit: Cell<(u32, usize)>,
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
    /// The private working directory `_x2.private_os_state` installed (ADRs 0207, 0208).
    #[cfg(unix)]
    private_cwd: Option<crate::os_state::PrivateCwd>,
    /// The private environment `_x2.private_os_state` installed (ADRs 0207, 0208), shared
    /// with the threads running C code of this interpreter.
    #[cfg(unix)]
    private_env: Option<Arc<crate::os_state::PrivateEnv>>,
    /// The thread registry and its stable execution blocks. Dropped after the heap.
    threads: Threads,
}

/// The running thread's VM context at a stable address in its registered block.
#[repr(C)]
pub struct VmThread {
    /// The runtime context; its `th` is the ABI thread handlers see.
    pub rt: Rt,
    /// The table threaded handlers dispatch through. A copy, so hooks rewrite it in place
    /// (D6, LuaJIT's `lj_dispatch_update`).
    #[cfg(not(target_family = "wasm"))]
    table: [Entry; 256],
    /// The table `table` copies, whose entries the CPU sampler's frame-change hooks forward to
    /// ([`crate::dispatch::profiled_entry`]).
    #[cfg(not(target_family = "wasm"))]
    pub(crate) unprofiled: &'static [Entry; 256],
    /// The `run_match` instantiation the `match` driver should run
    /// ([`crate::dispatch::match_key`]), kept up to date by [`Self::refresh_dispatch`].
    match_key: u8,
    pub(crate) local: VmLocal,
    /// Whether baseline-tier code may run now: false while tracing, monitoring or a
    /// recording needs every instruction interpreted (kept by `refresh_dispatch`; machine
    /// code reads it, docs/design/baseline-tier.md §8.3).
    pub baseline_allowed: bool,
    /// Forced switches the GIL holder has put off in a row because a recording was in progress
    /// (reset at each hand-off; see [`MAX_DEFERRED_SWITCHES`]).
    deferred_switches: u32,
    /// Execution state that belongs to this thread's JIT and baseline activations.
    pub jit_local: JitLocal,
    pub(crate) shared: SharedVm,
    state: *mut ThreadState,
    dispatch_initialized: bool,
    exit_profiles: Option<(ProfileOptions, fn(&mut VmThread, ProfileOptions))>,
}

/// Borrowed shared interpreter state, accessed exclusively by the GIL holder.
pub(crate) struct SharedVm(NonNull<Interpreter>);

impl SharedVm {
    pub(crate) const fn get(&self) -> &Interpreter {
        // SAFETY: execution keeps the interpreter alive and serializes shared access.
        unsafe { self.0.as_ref() }
    }

    pub(crate) const fn get_mut(&mut self) -> &mut Interpreter {
        // SAFETY: as above; the borrow does not cross a release point.
        unsafe { self.0.as_mut() }
    }
}

const _: () = assert!(offset_of!(Interpreter, rt) == 0);

/// Entries of the interpreter’s name cache.
pub(crate) const NAME_SLOTS: usize = 256;

/// A name's storage index guarded by a dict keys version (namespace lookup) or type version
/// (JS instance field lookup). The collection epoch protects the unrooted name bits against
/// address reuse. Namespace lookups also record absent names and admission candidates.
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

impl Interpreter {
    /// Byte offset of an intrinsic's live value from `Thread`'s interpreter pointer.
    pub const fn intrinsic_offset(id: Intrinsic) -> usize {
        offset_of!(Self, intrinsics) + id as usize * size_of::<Value>()
    }

    /// Creates an interpreter, registers its main block, and initializes its object families.
    pub fn new(config: VmConfig) -> Result<Box<Self>, StartError> {
        if !crate::hot::COUNTERS && config.record != Record::Off {
            return Err(StartError::NoHotCounters);
        }
        if config.gc_verify {
            crate::frame::poison_dead_temporaries();
        }
        let rt = RtShared::new(Self::rt_config(&config), Self::hooks()).map_err(StartError::Heap)?;
        let mut interpreter = Self::assemble(config, rt)?;
        let vm = interpreter.main_context_mut();
        vm.rt
            .bootstrap()
            .map_err(|_| StartError::Bootstrap(pending_name(&vm.rt)))?;
        vm.init_runtime_types()
            .map_err(|_| StartError::Bootstrap(pending_name(&vm.rt)))?;
        Ok(interpreter)
    }

    /// The object-runtime settings of `config`.
    pub(crate) fn rt_config(config: &VmConfig) -> RtConfig {
        RtConfig {
            heap: HeapConfig {
                stress: config.gc_stress,
                collect_at: config.gc_at,
                verify: config.gc_verify,
                recycle: true,
                ..HeapConfig::default()
            },
            native_stack_bytes: config.native_stack_bytes,
            hash_seed: config.hash_seed,
        }
    }

    /// The interpreter's entry points into this crate, for the object runtime.
    pub(crate) const fn hooks() -> Hooks {
        Hooks { call: call_hook }
    }

    /// Boxes an interpreter over the shared object state `rt`, registers its main thread on
    /// the calling OS thread and makes it current with its GIL held, and installs its roots;
    /// nothing is allocated in its heap. [`Self::new`] then bootstraps the runtime; a restore
    /// from a heap image ([`crate::image`]) loads it instead.
    pub(crate) fn assemble(config: VmConfig, rt: RtShared) -> Result<Box<Self>, StartError> {
        let mut interpreter = Box::new(Self {
            rt: UnsafeCell::new(rt),
            recursion_limit: config.recursion_limit,
            pending_shared_poll: 0,
            monitoring: crate::trace::MonitoringSets::new(),
            hot: HotState::new(&config),
            fail_materialise: false,
            jit: None,
            name_cache: [const { Cell::new(NameSlot::EMPTY) }; NAME_SLOTS],
            js_field: Cell::new(NameSlot::EMPTY),
            js_named: core::cell::OnceCell::new(),
            function_module: Cell::new((0, 0)),
            js_array_binding: Cell::default(),
            js_native_next: Default::default(),
            js_native_self: Default::default(),
            js_array_species: Cell::default(),
            js_front_chain: Cell::default(),
            js_assign_layout: Cell::default(),
            js_instance_targets: [const { Cell::new(None) }; 4],
            js_instance_answers: [const { Cell::new((0, 0, false)) }; 4],
            js_caught_types: [const { Cell::new(0) }; 4],
            js_error_classes: [const { Cell::new((0, false)) }; 8],
            js_plain_args: [const { Cell::new(0) }; 4],
            js_promise: crate::js_runtime::PromiseRealm::new(),
            js_stack_limit: Cell::new((0, 0)),
            cache_stats: config.cache_stats.then(Box::default),
            config,
            builtins: Value::NONE,
            modules: Value::NONE,
            sys_module: Value::NONE,
            intrinsics: [Value::UNBOUND; INTRINSICS],
            common: [Value::UNBOUND; COMMON_CONSTS],
            signal_hook: None,
            interrupt_hook: None,
            warning_hook: None,
            sourced_warning_hook: None,
            audit_hook: None,
            audit_callbacks: false,
            function_watch_hook: None,
            collection_hook: None,
            task_step_hooks: None,
            context_hooks: None,
            collection_baseline: HeapStats::default(),
            collection_pending: None,
            servicing_queues: false,
            queued_collections: 0,
            gc_frame: null_mut(),
            flush_hook: None,
            rooted_stdio: None,
            quiet_weak_callback: None,
            next_function_version: 1,
            types: Vec::new(),
            states: Vec::new(),
            exit_hooks: Vec::new(),
            teardown_hooks: Vec::new(),
            finalizing: false,
            native_modules: BTreeMap::new(),
            js_internal_modules: BTreeMap::new(),
            library_ports: BTreeMap::new(),
            natives_initialized: BTreeSet::new(),
            native_reinit: 0,
            superseded_types: Vec::new(),
            roots: VmRoots {
                interpreter: null_mut(),
            },
            gil: Arc::new(Gil::new(null())),
            parking: ParkingLot::default(),
            thread_exit_hooks: Vec::new(),
            module_locks: import::ModuleLocks::default(),
            #[cfg(unix)]
            private_cwd: None,
            #[cfg(unix)]
            private_env: None,
            threads: Threads::empty(),
        });
        let ptr = NonNull::from(&mut *interpreter);
        interpreter.roots.interpreter = ptr.as_ptr();
        // SAFETY: the interpreter is boxed and owns the resulting block.
        let mut main =
            unsafe { ThreadState::new(ptr, config.stack_bytes) }.map_err(StartError::Stack)?;
        #[cfg(windows)]
        let native_stack_bytes = {
            let here = (&raw const main).addr();
            crate::threads::recursion_budget(
                here.saturating_sub(gc::current_stack_limit()),
                config.native_stack_bytes,
            )
        };
        #[cfg(not(windows))]
        let native_stack_bytes = config.native_stack_bytes;
        main.bind_current_thread(native_stack_bytes);
        main.kind = ThreadKind::Main;
        let main = interpreter.register_thread(main);
        interpreter.threads.set_main(main.as_ptr());
        interpreter.threads.set_active(main.as_ptr());
        interpreter.gil = Arc::new(Gil::new(main.as_ptr()));
        // SAFETY: the freshly registered main block is live and is this OS thread's block.
        unsafe {
            gil::set_current_thread_state(main.as_ptr());
            gil::set_holds_gil(true);
            let vm = &mut *VmThread::activate_thread(main);
            vm.rt.heap_mut().set_stack_base((*main.as_ptr()).stack_base);
            let source: NonNull<dyn RootSource> = NonNull::from(&mut interpreter.roots);
            vm.rt.heap_mut().set_root_source(Some(source));
        }
        Ok(interpreter)
    }

    /// The interpreter's original thread context, while the caller holds its GIL as main.
    pub fn main_context_mut(&mut self) -> &mut VmThread {
        assert_eq!(self.threads.active(), self.threads.main());
        assert!(gil::holds_gil());
        // SAFETY: the main block is registered and the caller holds its GIL.
        unsafe { &mut *ThreadState::context(self.threads.main()) }
    }

    /// The shared GIL handle.
    pub const fn gil(&self) -> &Arc<Gil> {
        &self.gil
    }

    /// The interpreter's registered thread blocks.
    pub const fn threads(&self) -> &Threads {
        &self.threads
    }

    /// Interpreter settings; the JIT loop threshold can change at a guest's request.
    pub const fn config(&self) -> &VmConfig {
        &self.config
    }

    /// The shared object state, read under this interpreter's GIL.
    pub const fn shared(&self) -> &RtShared {
        // SAFETY: the GIL serializes access to the object's shared storage.
        unsafe { &*self.rt.get() }
    }

    /// This interpreter's `sys.modules` mapping.
    pub const fn modules(&self) -> Value {
        self.modules
    }

    /// This interpreter's canonical `sys` module.
    pub const fn sys_module(&self) -> Value {
        self.sys_module
    }

    /// The value of a shared native-state key, or `UNBOUND` before it is set.
    pub fn state(&self, key: &'static StateKey) -> Value {
        debug_assert!(!key.is_per_thread());
        key.slot()
            .and_then(|slot| self.states.get(slot))
            .copied()
            .unwrap_or(Value::UNBOUND)
    }

    /// The value-stack frame whose finalizer service is running, or null.
    pub const fn gc_frame(&self) -> *mut Value {
        self.gc_frame
    }

    /// The type registered under a shared key.
    #[inline]
    pub fn registered_type(&self, key: &'static TypeKey) -> Option<Gc<Type>> {
        let value = *self.types.get(key.slot()?)?;
        if value.is_none() {
            return None;
        }
        // SAFETY: shared type slots contain only registered, rooted types or None.
        Some(unsafe { Gc::from_header(NonNull::new_unchecked(value.as_ptr::<GcHeader>())) })
    }

    fn change_shared_poll(&mut self, set: u32, clear: u32) {
        self.pending_shared_poll = (self.pending_shared_poll | set) & !clear;
        let mut state = self.threads.head();
        while !state.is_null() {
            // SAFETY: this GIL protects registry lifetime; poll changes are atomic.
            unsafe {
                let th = &*(*state).thread();
                if set != 0 {
                    th.request_poll(set);
                }
                if clear != 0 {
                    th.clear_poll(clear);
                }
                state = (*state).next();
            }
        }
    }

    /// Registers a prepared block with the current cached recursion limit.
    pub(crate) fn register_thread(&mut self, state: Box<ThreadState>) -> NonNull<ThreadState> {
        // SAFETY: the box owns the initialized, unpublished context.
        let owner = unsafe { (*ThreadState::context(&*state)).interpreter_ptr() };
        assert_eq!(
            owner,
            ptr::from_mut(self),
            "thread block belongs to another interpreter"
        );
        // SAFETY: the block has not been published or used for execution.
        unsafe {
            let th = &mut *state.thread().cast_mut();
            th.set_recursion_limit(self.recursion_limit);
            if self.pending_shared_poll != 0 {
                th.request_poll(self.pending_shared_poll);
            }
        }
        self.threads.register(state)
    }
}

impl VmThread {
    /// Byte offset of the handled-exception stack's top relative to the ABI thread.
    pub const EXC_TOP_OFFSET: usize = offset_of!(Self, local.exc_top) - offset_of!(Self, rt.th);

    /// Byte offset of the baseline eligibility flag relative to the ABI thread.
    pub const BASELINE_ALLOWED_OFFSET: usize =
        offset_of!(Self, baseline_allowed) - offset_of!(Self, rt.th);

    /// Byte offset of JIT-local state relative to the ABI thread.
    pub const JIT_LOCAL_OFFSET: usize = offset_of!(Self, jit_local) - offset_of!(Self, rt.th);

    /// Creates a context before the owning thread block is placed and linked.
    pub(crate) unsafe fn new_context(mut th: Thread, interpreter: NonNull<Interpreter>) -> Self {
        // SAFETY: the interpreter is live and its object runtime is a stable inline prefix.
        let (rt, limit, deopt_seed) = unsafe {
            let raw = interpreter.as_ptr();
            (
                NonNull::new_unchecked(raw.cast::<RtShared>()),
                (*raw).config.recursion_limit,
                (*raw).config.deopt_seed,
            )
        };
        th.set_recursion_limit(limit);
        Self {
            // SAFETY: the caller keeps the interpreter live until the context has ended.
            rt: unsafe { Rt::new(th, rt, 0) },
            #[cfg(not(target_family = "wasm"))]
            table: THREADED,
            #[cfg(not(target_family = "wasm"))]
            unprofiled: &THREADED,
            match_key: match_key(false, PLAIN),
            local: VmLocal::new(deopt_seed),
            baseline_allowed: true,
            deferred_switches: 0,
            jit_local: JitLocal::new(),
            shared: SharedVm(interpreter),
            state: null_mut(),
            dispatch_initialized: false,
            exit_profiles: None,
        }
    }

    /// Links a context at its final address to the thread block that owns it.
    pub(crate) unsafe fn link_context(vm: *mut Self, state: *mut ThreadState) {
        // SAFETY: the constructor has sole access to both placed values until registration.
        unsafe {
            (*vm).state = state;
            (*vm).local.exc_top.set(&raw const (*state).exc_bottom);
            Rt::link_thread(&raw mut (*vm).rt, vm.cast());
        }
    }

    /// Stable identity of the interpreter shared by these threads.
    #[inline(always)]
    pub const fn interpreter_ptr(&self) -> *mut Interpreter {
        self.shared.0.as_ptr()
    }

    /// Interpreter-wide read-only state, borrowed while this block holds the GIL.
    pub const fn interpreter(&self) -> &Interpreter {
        self.shared.get()
    }

    pub(crate) const fn shared_mut(&mut self) -> &mut Interpreter {
        self.shared.get_mut()
    }

    /// The VM context linked to a runtime, borrowed without mutation.
    ///
    /// # Safety
    /// `rt` is a live VM runtime whose context is not mutated during the borrow.
    #[inline(always)]
    pub const unsafe fn from_rt_ref(rt: &Rt) -> &Self {
        // SAFETY: the caller guarantees a live readable context.
        unsafe { &*rt.thread().vm().cast::<Self>() }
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
        self.rt.set_call_window_floor(call_window_floor);
        traceback::init(self)
    }

    /// The interpreter state a thread pointer belongs to.
    ///
    /// # Safety
    /// `th` came from a `VmThread` (every thread pointer handlers and slow paths receive did),
    /// and no other reference to that state is used while the result is.
    #[inline(always)]
    pub const unsafe fn from_thread<'a>(th: *mut Thread) -> &'a mut Self {
        // SAFETY: the caller guarantees exclusive access to the linked context.
        unsafe { &mut *Self::from_thread_ptr(th) }
    }

    /// The VM context linked to `th`, without borrowing either context.
    ///
    /// # Safety
    /// `th` is a live VM thread with its context link installed.
    #[inline(always)]
    pub const unsafe fn from_thread_ptr(th: *const Thread) -> *mut Self {
        // SAFETY: the caller guarantees that the thread and its link are live.
        unsafe { (*th).vm().cast() }
    }

    /// The VM context linked to `th`, borrowed for reading.
    ///
    /// # Safety
    /// As for [`Self::from_thread_ptr`]; the linked context is not mutated while the returned
    /// reference is in use, except through interior mutability.
    #[inline(always)]
    pub const unsafe fn from_thread_ref<'a>(th: *const Thread) -> &'a Self {
        // SAFETY: the caller guarantees a readable linked context.
        unsafe { &*Self::from_thread_ptr(th) }
    }

    /// The interpreter state around a runtime, for code that receives `&mut Rt` (the call
    /// hook, native methods of the runtime types).
    ///
    /// # Safety
    /// `rt` is the `rt` field of a live `VmThread` (true of every runtime this crate
    /// creates), and the caller uses only the returned reference until it is dropped.
    #[inline(always)]
    pub const unsafe fn from_rt(rt: &mut Rt) -> &mut Self {
        // SAFETY: the caller guarantees a linked runtime and exclusive access to its context.
        unsafe { &mut *rt.thread().vm().cast::<Self>() }
    }

    /// The thread pointer handed to drivers, handlers and slow paths.
    #[inline(always)]
    pub const fn thread_ptr(&mut self) -> *mut Thread {
        let vm = ptr::from_mut(self);
        // SAFETY: `vm` was just taken from a live exclusive reference.
        unsafe { &raw mut (*vm).rt.th }
    }

    /// Interpreter settings; the JIT loop threshold can change at a guest's request.
    #[inline]
    pub const fn config(&self) -> &VmConfig {
        &self.shared.get().config
    }

    /// Sets the JIT loop threshold used when a counter is next armed.
    pub fn set_jit_hotloop(&mut self, hotloop: u16) {
        self.shared.get_mut().config.jit_hotloop = hotloop;
    }

    /// Applies the tiered JavaScript warmup ([`VmConfig::warm_up_for`]) to counters armed from
    /// now on: a JavaScript main run in this process warms up as `x2 FILE` runs it.
    pub fn warm_up_for_js(&mut self) {
        self.shared.get_mut().config.warm_up_for(true);
    }

    /// The value and native stack limits for a foreign thread preparing to take the GIL.
    ///
    /// # Safety
    /// `vm` points to a live interpreter.
    pub(crate) const unsafe fn thread_stack_limits_unlocked(vm: *const Interpreter) -> (usize, usize) {
        // SAFETY: caller contract; these two fields are written only by `Interpreter::new`.
        unsafe {
            (
                (&raw const (*vm).config.thread_stack_bytes).read(),
                (&raw const (*vm).config.native_stack_bytes).read(),
            )
        }
    }

    /// The thread part of the child side of `fork()` (CPython's `PyOS_AfterFork_Child`): the
    /// forking thread becomes the main thread, the states of the threads that do not exist in
    /// the child are freed, and the GIL, the parking lot, the module import locks and the
    /// signal wake-up word start afresh. The old GIL is leaked: a thread that vanished may have
    /// held its mutex.
    pub fn after_fork_child(&mut self) {
        // Darwin copied the MAP_JIT pages, but execute access is a thread setting.
        // Restore it before any callback or suspended native frame runs inherited code.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        pal::memory::enable_jit_execution();
        let current = self.state;
        assert!(!current.is_null(), "fork() from a thread running Python");
        ThreadReaders::after_fork_child();
        // The default libuv loop's kernel state is the parent's until remade.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        crate::js_runtime::event_loop::after_fork_child();
        // The sampler's helper thread exists only in the parent; never join it in the child.
        crate::cpu_profile::discard_after_fork(self);
        crate::stack_sampler::discard_after_fork(self);
        let old_main = self.threads().main();
        if !old_main.is_null() && old_main != current {
            // SAFETY: the fork survivor holds the GIL; the former main block is still live.
            let bits = unsafe { (*(*old_main).thread()).pending_poll() };
            self.rt.th.request_poll(
                bits & (Thread::POLL_SIGNAL | Thread::POLL_REMOTE | Thread::POLL_PENDING_CALL),
            );
        }
        self.shared.get_mut().threads.set_main(current);
        if let Some(engine) = self.shared.get().jit {
            // SAFETY: the survivor holds the GIL and the engine is registered.
            unsafe { engine.as_ref() }.after_fork_child(self);
        }
        let mut state = self.shared.get_mut().threads.head();
        while !state.is_null() {
            // SAFETY: registered states are live while registered; `next` is read before the
            // state is freed.
            let next = unsafe { (*state).next() };
            if state != current {
                // SAFETY: the state is registered and not active, and its OS thread does not
                // exist in the child.
                drop(unsafe {
                    self.shared
                        .get_mut()
                        .threads
                        .unregister(NonNull::new_unchecked(state))
                });
            }
            state = next;
        }
        // SAFETY: the active state is registered and belongs to the calling thread.
        unsafe { (*current).promote_main_after_fork() };
        // SAFETY: the current block remains registered and is now the sole OS thread.
        self.rt
            .heap_mut()
            .set_stack_base(unsafe { (*current).stack_base });
        let lock = Gil::new(current);
        lock.set_interval_us(self.shared.get_mut().gil.interval_us());
        lock.set_eval_breaker(self.rt.thread().poll_word());
        core::mem::forget(replace(&mut self.shared.get_mut().gil, Arc::new(lock)));
        self.shared.get_mut().parking = ParkingLot::default();
        self.shared.get_mut().module_locks = import::ModuleLocks::default();
        self.local.stop = [const { None }; 2];
        self.rt.th.clear_poll(Thread::POLL_GIL);
        gil::set_current_thread_state(current);
        gil::set_holds_gil(true);
    }

    /// Takes a registered state that is not active out of the registry (the C API's
    /// `PyThreadState_Delete` of a detached state); the caller frees it.
    ///
    /// # Safety
    /// `state` is registered here, not active, and no OS thread runs on it.
    pub unsafe fn unregister_thread(&mut self, state: NonNull<ThreadState>) -> Box<ThreadState> {
        // SAFETY: caller contract; the block's tables are disjoint from this runtime.
        unsafe {
            (*state.as_ptr()).detach_context_frames(&mut self.rt);
            self.shared.get_mut().threads.unregister(state)
        }
    }

    /// Whether the baseline tier may run: configured on and not excluded by a mode that
    /// steps, records or counts every interpreted instruction.
    #[cfg(not(target_family = "wasm"))]
    pub const fn baseline_enabled(&self) -> bool {
        !matches!(self.shared.get().config.baseline, Baseline::Off)
            && !self.shared.get().config.step_reenter
            && matches!(self.shared.get().config.record, Record::Off)
            && !self.shared.get().config.cache_stats
    }

    /// The dispatch table threaded handlers jump through.
    #[inline(always)]
    #[cfg(not(target_family = "wasm"))]
    pub(crate) const fn dispatch_table(&self) -> *const Entry {
        self.table.as_ptr()
    }

    /// The `--cache-stats` counters, when that mode is on.
    pub fn cache_stats(&self) -> Option<&CacheStats> {
        self.shared.get().cache_stats.as_deref()
    }

    /// The `--cache-stats` counters, mutably (quickening and the counting driver).
    pub(crate) fn cache_stats_mut(&mut self) -> Option<&mut CacheStats> {
        self.shared.get_mut().cache_stats.as_deref_mut()
    }

    /// One fair coin flip from `--deopt-stress`'s seeded xorshift generator.
    pub const fn deopt_coin(&mut self) -> bool {
        let mut x = self.local.deopt_rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.local.deopt_rng = x;
        x & 1 == 1
    }

    /// The interpreter's thread states (docs/design/threads.md §3).
    pub const fn threads(&self) -> &Threads {
        &self.shared.get().threads
    }

    /// The `BASE` of the frame that started the finalizers and weak-reference callbacks
    /// running now; null when none run.
    ///
    /// CPython's `gcstate->frame`: the remote unwinder puts its `<GC>` frame there.
    pub const fn gc_frame(&self) -> *mut Value {
        self.shared.get().gc_frame
    }

    /// Registers `state` with this interpreter: the collector scans it from now on, and the
    /// registry owns it.
    pub fn register_thread(&mut self, state: Box<ThreadState>) -> NonNull<ThreadState> {
        self.shared.get_mut().register_thread(state)
    }

    /// The interpreter's thread states, mutably (thread start and end).
    pub(crate) const fn threads_mut(&mut self) -> &mut Threads {
        &mut self.shared.get_mut().threads
    }

    /// The interpreter's GIL.
    pub const fn gil(&self) -> &Arc<Gil> {
        &self.shared.get().gil
    }

    /// The per-module import locks.
    pub(crate) const fn module_locks_mut(&mut self) -> &mut import::ModuleLocks {
        &mut self.shared.get_mut().module_locks
    }

    /// Registers cleanup that every thread runs, under the GIL, before it ends (`_thread`
    /// clears the thread's `_local` dicts); a hook registered twice runs once.
    pub fn add_thread_exit_hook(&mut self, hook: ThreadExitHook) {
        if !self
            .shared
            .get()
            .thread_exit_hooks
            .iter()
            .any(|&known| ptr::fn_addr_eq(known, hook))
        {
            self.shared.get_mut().thread_exit_hooks.push(hook);
        }
    }

    /// Runs the thread exit hooks for the running thread; an exception they leave is
    /// discarded.
    pub(crate) fn run_thread_exit_hooks(&mut self) {
        let mut index = 0;
        while let Some(&hook) = self.shared.get_mut().thread_exit_hooks.get(index) {
            hook(self);
            if self.rt.is_pending() {
                self.rt.clear_exception();
            }
            index += 1;
        }
    }

    /// Takes the running thread's `state` out of the registry, for its
    /// thread's end; the caller releases the GIL and then frees the state.
    pub fn retire_thread(&mut self, state: NonNull<ThreadState>) -> Box<ThreadState> {
        // SAFETY: the running thread's registered block; its tables are disjoint from this
        // runtime.
        unsafe { (*state.as_ptr()).detach_context_frames(&mut self.rt) };
        self.shared.get_mut().threads.set_active(null_mut());
        // SAFETY: the state is registered here and no longer active.
        unsafe { self.shared.get_mut().threads.unregister(state) }
    }

    /// Whether the running thread is the interpreter's main thread, where Python signal
    /// handlers run.
    pub fn is_main_thread(&self) -> bool {
        let active = self.shared.get().threads.active();
        !active.is_null() && active == self.shared.get().threads.main()
    }

    /// Whether thread states other than the running thread's exist.
    pub fn has_other_threads(&self) -> bool {
        self.shared.get().threads.several()
    }

    /// The running thread's serial: unique in the process, never reused.
    pub fn thread_serial(&self) -> u64 {
        let active = self.shared.get().threads.active();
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
        let mut state = self.shared.get().threads.head();
        while !state.is_null() {
            // SAFETY: registered states are live while registered.
            unsafe {
                if (*state).ident() == ident {
                    return NonNull::new(state);
                }
                state = (*state).next();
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
        let mut state = self.shared.get().threads.head();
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
                state = (*state).next();
            }
        }
        None
    }

    /// `_thread._get_main_thread_ident()`: the ident of the main thread.
    pub fn main_thread_ident(&self) -> u64 {
        let main = self.shared.get().threads.main();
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
        let active = self.shared.get_mut().threads.active();
        // SAFETY: the running thread's state is registered; the dict is a root through it.
        unsafe { (*active).dict = fresh };
        Ok(Gc::<Dict>::downcast(fresh).expect("a fresh dict"))
    }

    /// The running thread's dict, if it has one.
    pub fn existing_thread_dict(&self) -> Option<Gc<Dict>> {
        let active = self.shared.get().threads.active();
        if active.is_null() {
            return None;
        }
        // SAFETY: a non-null active state is registered while its thread runs Python.
        Gc::<Dict>::downcast(unsafe { (*active).dict })
    }

    /// Whether a JIT or `--record` recording is in progress: a GIL hand-off waits for its end
    /// (docs/design/threads.md §7.3).
    fn recording_now(&self) -> bool {
        self.shared.get().hot.recording()
            || self.shared.get().jit.is_some_and(|engine| {
                // SAFETY: a registered engine lives as long as this interpreter.
                unsafe { engine.as_ref() }.is_recording()
            })
    }

    /// Stops a JIT or `--record` recording in progress, for `reason`: the running thread is
    /// about to release the GIL while other threads exist (docs/design/threads.md §7.3), or
    /// to switch execution contexts (ADR 0179). A recording follows one execution.
    pub(crate) fn abort_recording(&mut self, reason: &'static str) {
        if let Some(engine) = self.shared.get_mut().jit {
            // SAFETY: a registered engine lives as long as this interpreter; its methods take
            // `&self` and may be called with the interpreter borrowed (`jit_api` module docs).
            let engine = unsafe { engine.as_ref() };
            if engine.is_recording() {
                engine.abort_recording(self, reason);
            }
        }
        if self.shared.get_mut().hot.recording() {
            crate::record::abort(self, reason);
        }
    }

    /// The running thread's registered block.
    pub(crate) const fn thread_state(&self) -> *mut ThreadState {
        self.state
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
        let state =
            NonNull::new(self.shared.get_mut().threads.active()).expect("a running thread state");
        // SAFETY: the running thread's state is registered while it runs; its word is atomic.
        let word: &WaitWord = unsafe { &(*state.as_ptr()).wake };
        word.set(0);
        if let Some(key) = key {
            self.shared.get_mut().parking.enqueue(key, state);
        }
        let main = self.is_main_thread();
        let stops = self.local.stop.clone();
        #[expect(
            clippy::deref_addrof,
            reason = "the raw pointer unties the reference from the `self` borrow below"
        )]
        // SAFETY: the poll word lives in the interpreter, which outlives this call; it is an
        // atomic, read without the GIL.
        let poll: &AtomicU32 = unsafe { &*(&raw const self.rt.th.poll) };
        let waited = self.allow_threads(|| {
            loop {
                // Read before the signal/stop checks and waited on: a wake raised after the
                // checks changes the word ([`gil::wake_signal`]), so the wait returns at once.
                let seen = word.get();
                if seen & gil::UNPARKED != 0 {
                    return Wait::Woken;
                }
                if main && poll.load(Ordering::Relaxed) & Thread::POLL_SIGNAL != 0 {
                    return Wait::Interrupted;
                }
                if stops
                    .iter()
                    .any(|slot| slot.as_ref().is_some_and(|stop| stop.is_pending()))
                {
                    return Wait::Interrupted;
                }
                match word.wait(seen, deadline) {
                    Wait::TimedOut => return Wait::TimedOut,
                    #[cfg(target_os = "emscripten")]
                    Wait::Unavailable => return Wait::Unavailable,
                    _ => {}
                }
            }
        });
        if let Some(key) = key {
            self.shared.get_mut().parking.remove(key, state);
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
        let Some(waiter) = self.shared.get_mut().parking.pop(key) else {
            return false;
        };
        wake_parked(waiter);
        true
    }

    /// Wakes every thread waiting on `key`; returns how many.
    pub fn unpark_all(&mut self, key: usize) -> usize {
        let waiters = self.shared.get_mut().parking.pop_all(key);
        for &waiter in &waiters {
            wake_parked(waiter);
        }
        waiters.len()
    }

    /// Takes up execution of a registered block after taking its interpreter's GIL.
    ///
    /// # Safety
    /// `incoming` is live and registered, the calling OS thread owns it, and that thread
    /// holds its interpreter's GIL. The returned pointer addresses this block alone.
    pub unsafe fn activate_thread(incoming: NonNull<ThreadState>) -> *mut Self {
        // SAFETY: the caller guarantees a live registered block and exclusive GIL ownership.
        unsafe {
            let state = incoming.as_ptr();
            let raw = ThreadState::context(state);
            let vm = &mut *raw;
            let changed = vm.shared.get().threads.active() != state;
            gil::set_current_thread_state(state);
            if changed {
                vm.shared.get_mut().threads.set_active(state);
                vm.rt.heap_mut().set_stack_base((*state).stack_base);
            }
            vm.gil().set_eval_breaker(vm.rt.thread().poll_word());
            #[cfg(unix)]
            {
                let interpreter = vm.shared.get();
                crate::os_state::activate(
                    interpreter.private_cwd.as_ref(),
                    interpreter.private_env.as_ref(),
                );
            }
            if let Some(engine) = vm.shared.get().jit {
                engine.as_ref().resume_thread(vm);
            }
            if !vm.dispatch_initialized {
                vm.refresh_dispatch();
                vm.dispatch_initialized = true;
            }
            crate::trace::after_switch_in(vm);
            raw
        }
    }

    /// Makes an unregistered block of this interpreter without starting another OS thread.
    pub fn new_thread_state(&self, stack_bytes: usize) -> io::Result<Box<ThreadState>> {
        // SAFETY: the interpreter cannot be used after it ends; the box alone cannot execute.
        unsafe { ThreadState::new(self.shared.0, stack_bytes) }
    }

    /// Requests interpreter-wide collector queue service, including on future attachments.
    pub fn request_collector_queues(&mut self) {
        self.shared
            .get_mut()
            .change_shared_poll(Thread::POLL_WEAKREF, 0);
    }

    /// Changes the interpreter recursion limit and refreshes every block's cached copy.
    pub fn set_recursion_limit(&mut self, limit: u32) {
        self.shared.get_mut().recursion_limit = limit;
        self.rt.thread_mut().set_recursion_limit(limit);
        let mut state = self.threads().head();
        while !state.is_null() {
            // SAFETY: only the GIL holder reads or writes interpreter recursion limits.
            unsafe {
                if state != self.state {
                    (*(*state).thread().cast_mut()).set_recursion_limit(limit);
                }
                state = (*state).next();
            }
        }
    }

    /// The shared epoch for work scoped to one GIL holder.
    pub const fn thread_switch_epoch(&self) -> u64 {
        self.shared.get().threads.epoch()
    }

    /// The registered thread states other than the running one (each parked: only the GIL
    /// holder inspects or updates their local fields).
    pub(crate) fn parked_thread_states(&self) -> Vec<NonNull<ThreadState>> {
        let active = self.shared.get().threads.active();
        let mut parked = Vec::new();
        let mut state = self.shared.get().threads.head();
        while !state.is_null() {
            if state != active {
                parked.extend(NonNull::new(state));
            }
            // SAFETY: registered states are live while registered.
            state = unsafe { (*state).next() };
        }
        parked
    }

    /// Replaces the dispatch table (D6): tracing hooks, profilers and the step-reenter mode
    /// install whole tables; running handlers pick the new entries at their next dispatch.
    #[cfg(not(target_family = "wasm"))]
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

    /// Whether a nested activation holds the JIT engine's recording suspended
    /// ([`Self::suspend_jit_recording`]): the recording state is then not installed while
    /// the engine still records.
    #[inline(always)]
    pub(crate) const fn jit_recording_suspended(&self) -> bool {
        self.local.recording_suspended != 0
    }

    /// Suspends the JIT engine's active recording, if any (a `--record` text recording is
    /// left alone), for a nested activation: the normal dispatch state is installed until
    /// [`Self::resume_jit_recording`]. True when it suspended one. Every nested driver
    /// entry calls it, so the no-recording case is one inlined test.
    #[inline(always)]
    pub(crate) fn suspend_jit_recording(&mut self) -> bool {
        unlikely(self.recording()) && self.suspend_active_recording()
    }

    /// [`Self::suspend_jit_recording`] while this thread records.
    #[inline(never)]
    fn suspend_active_recording(&mut self) -> bool {
        let Some(engine) = self.shared.get_mut().jit else {
            return false;
        };
        // SAFETY: a registered engine lives as long as this thread.
        let sink = unsafe { engine.as_ref() }.record_sink();
        let records = sink.is_some_and(|sink| !sink.follows_nested());
        if !records || self.shared.get_mut().hot.recording() {
            return false;
        }
        self.local.recording_suspended += 1;
        self.refresh_dispatch();
        true
    }

    /// Ends a suspension of [`Self::suspend_jit_recording`]: the recording dispatch state is
    /// installed again if the recording is still active.
    #[inline(never)]
    pub(crate) fn resume_jit_recording(&mut self) {
        self.local.recording_suspended = self.local.recording_suspended.saturating_sub(1);
        self.refresh_dispatch();
    }

    /// Installs the dispatch state the thread's modes ask for (D6), in place: the tracing
    /// table while a tracing function is active (`sys.settrace` & co.), else the recording
    /// table while a loop is recorded (`--record`), else the configured table (step-reenter,
    /// `--cache-stats`, `--deopt-stress`, or the plain threaded table), with the CPU sampler's
    /// frame-change hooks over it while the thread's sampler runs; and the matching
    /// `run_match` key. Running threaded handlers pick the new table at their next dispatch;
    /// a running `match` driver leaves at its next out-of-line step and re-enters with the
    /// new key.
    pub(crate) fn refresh_dispatch(&mut self) {
        // The three switches, not a copy of the whole (large) configuration: this is inlined
        // into drivers, whose native frame every nested activation pays for.
        let (step_reenter, cache_stats, quicken) = {
            let config = &self.shared.get_mut().config;
            (config.step_reenter, config.cache_stats, config.quicken)
        };
        let tracing = self.local.trace.active();
        let jit_records = self.local.recording_suspended == 0
            && self.shared.get_mut().jit.is_some_and(|engine| {
                // SAFETY: a registered engine lives as long as this thread.
                unsafe { engine.as_ref() }.record_sink().is_some()
            });
        let recording = !tracing && (self.shared.get_mut().hot.recording() || jit_records);
        self.baseline_allowed = !tracing && !recording;
        #[cfg(not(target_family = "wasm"))]
        {
            let table = if tracing {
                &TRACING
            } else if recording {
                &RECORDING
            } else if step_reenter {
                &STEPPING
            } else if cache_stats {
                &COUNTING
            } else if quicken == Quicken::DeoptStress {
                &STRESS
            } else {
                &THREADED
            };
            self.table = *table;
            self.unprofiled = table;
            // SAFETY: the running thread's registered block; the GIL guards its sampler slot.
            if !self.state.is_null() && unsafe { (*self.state).cpu_sampler.is_some() } {
                for byte in 0..=u8::MAX {
                    if let Some(entry) = profiled_entry(byte) {
                        self.table[usize::from(byte)] = entry;
                    }
                }
            }
        }
        let step = step_reenter || tracing;
        let mode = if recording {
            RECORD
        } else if cache_stats {
            // Execution counts are not collected under step-reenter (caches.md §5).
            if step { PLAIN } else { COUNT }
        } else if quicken == Quicken::DeoptStress {
            DEOPT
        } else {
            PLAIN
        };
        self.match_key = match_key(step, mode);
    }

    /// Switches every driver of this thread into or out of tracing (`sys.settrace` & co.,
    /// [`crate::trace`]); the caller has updated `trace` first. With tracing on, the threaded
    /// table becomes `TRACING` (every handler leaves at the instruction boundary before
    /// running anything) and the `match` driver steps, so `dispatch::execute` calls
    /// `trace::before_instruction` before each instruction; switching on also aborts an
    /// active `--record` recording. Off restores the configured table.
    pub(crate) fn set_tracing(&mut self, on: bool) {
        if on {
            crate::record::abort(self, "tracing started");
        }
        if let Some(engine) = self.shared.get_mut().jit {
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
    #[cfg(not(target_family = "wasm"))]
    pub fn set_jit_engine(&mut self, engine: Box<dyn JitEngine>) {
        self.drop_jit_engine();
        // The thread owns the allocation from here on; `drop_jit_engine` turns it back into the
        // box and frees it.
        let engine = NonNull::from(Box::leak(engine));
        self.shared.get_mut().jit = Some(engine);
        if self.local.trace.active() {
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
        self.shared.get().jit
    }

    /// Flushes and frees the registered engine, if any.
    pub(crate) fn drop_jit_engine(&mut self) {
        if let Some(engine) = self.shared.get_mut().jit.take() {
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
        self.shared.get_mut().fail_materialise = true;
    }

    /// Consumes [`Self::fail_next_materialisation`]'s request.
    pub(crate) const fn take_materialise_failure(&mut self) -> bool {
        replace(&mut self.shared.get_mut().fail_materialise, false)
    }

    /// Hot-counter trips so far: `(loop trips, function-entry trips)`.
    pub const fn hot_trips(&self) -> (u64, u64) {
        (
            self.shared.get().hot.loop_trips,
            self.shared.get().hot.entry_trips,
        )
    }

    /// Creates (truncates) `path` and makes it the `--record=FILE` output; `OSError` when it
    /// cannot be created. Only meaningful with [`Record::File`].
    pub fn set_record_file(&mut self, path: &str) -> PyResult<()> {
        let Some(recorder) = self.shared.get_mut().hot.recorder.as_mut() else {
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
        self.shared
            .get_mut()
            .hot
            .recorder
            .as_mut()
            .map_or_default(|recorder| recorder.take_buffer())
    }

    /// Loads a compiled code unit (and its nested units) as a `Code` object.
    pub fn load_code(&mut self, unit: &CodeUnit) -> PyResult<Gc<Code>> {
        code::load(self, unit)
    }

    /// Loads the root of a code cache blob, leaving its children deferred.
    pub fn load_blob(&mut self, blob: compiler::cache::Blob) -> PyResult<Gc<Code>> {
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
        self.shared.get().builtins
    }

    /// Installs the `builtins` dict.
    pub const fn set_builtins(&mut self, builtins: Value) {
        self.shared.get_mut().builtins = builtins;
    }

    /// `sys.modules`, or `None` before the import system ran.
    #[inline]
    pub const fn modules(&self) -> Value {
        self.shared.get().modules
    }

    /// Installs `sys.modules`.
    pub const fn set_modules(&mut self, modules: Value) {
        self.shared.get_mut().modules = modules;
    }

    /// The interpreter's own `sys` module (`None` until the builtins crate installs it):
    /// what `print`, `input` and the `sys` internals use, as CPython reaches `sys` through the
    /// interpreter state even after `sys.modules['sys']` is deleted or replaced.
    #[inline]
    pub const fn sys_module(&self) -> Value {
        self.shared.get().sys_module
    }

    /// Records the canonical `sys` module (once, at install).
    #[inline]
    pub const fn set_sys_module(&mut self, module: Value) {
        self.shared.get_mut().sys_module = module;
    }

    /// The object `Constant::Intrinsic(intrinsic)` materialises to; `UNBOUND` until
    /// installed.
    #[inline]
    pub const fn intrinsic(&self, intrinsic: Intrinsic) -> Value {
        self.shared.get().intrinsics[intrinsic as usize]
    }

    /// Installs the object for an intrinsic (the builtins crate does, for all but
    /// `StopAsyncIteration`, before any code is loaded).
    pub const fn set_intrinsic(&mut self, intrinsic: Intrinsic, value: Value) {
        self.shared.get_mut().intrinsics[intrinsic as usize] = value;
    }

    /// The object `LOAD_COMMON_CONST` loads for `id`; `UNBOUND` until installed.
    #[inline]
    pub const fn common_const(&self, id: CommonConst) -> Value {
        self.shared.get().common[id as usize]
    }

    /// Installs a common constant (the builtins crate installs `all` and `any`).
    pub const fn set_common_const(&mut self, id: CommonConst, value: Value) {
        self.shared.get_mut().common[id as usize] = value;
    }

    /// Installs the hook that runs Python signal handlers when `POLL_SIGNAL` is set.
    pub const fn set_signal_hook(&mut self, hook: Option<SignalHook>) {
        self.shared.get_mut().signal_hook = hook;
    }

    /// Installs the hook [`Self::schedule_interrupt`] calls (the `signal` module's).
    pub const fn set_interrupt_hook(&mut self, hook: Option<InterruptHook>) {
        self.shared.get_mut().interrupt_hook = hook;
    }

    /// Makes `signum`'s Python handler pending for the main thread's next poll, as if the signal
    /// arrived, without running it (`PyErr_SetInterruptEx`); ignored and default dispositions
    /// do nothing, and so does an interpreter without a `signal` module.
    pub fn schedule_interrupt(&mut self, signum: i32) -> PyResult<()> {
        match self.shared.get_mut().interrupt_hook {
            Some(hook) => hook(self, signum),
            None => Ok(()),
        }
    }

    /// Installs (or with `None` removes) this thread's stop request for `kind`: once another
    /// OS thread triggers it and raises `POLL_ASYNC_EXC` on this thread's poll word, the next
    /// poll raises `SystemExit(1)` (`Worker.terminate`, ADR 0194) or `KeyboardInterrupt`
    /// (`_x2.interrupt`, ADR 0206). Blocking waits in x2 natives end there too.
    pub fn set_stop_request(&mut self, kind: StopKind, signal: Option<Arc<StopSignal>>) {
        self.local.stop[kind as usize] = signal;
    }

    /// Removes this thread's stop request for `kind` and clears `POLL_ASYNC_EXC` if no other
    /// asynchronous exception or stop request remains pending.
    pub fn clear_stop_request(&mut self, kind: StopKind) {
        self.local.stop[kind as usize] = None;
        if self.local.async_exc.is_none() && !self.has_pending_stop() {
            self.rt.th.clear_poll(Thread::POLL_ASYNC_EXC);
        }
    }

    /// Whether any stop request installed on this thread is currently triggered.
    pub fn has_pending_stop(&self) -> bool {
        self.local
            .stop
            .iter()
            .any(|slot| slot.as_ref().is_some_and(|stop| stop.is_pending()))
    }

    /// The active interruptible stop signal for this thread, if any (used by blocking POSIX
    /// natives to watch the lazy wake-up pipe).
    pub fn interrupt_signal(&self) -> Option<Arc<StopSignal>> {
        self.local.stop[StopKind::KeyboardInterrupt as usize]
            .clone()
            .or_else(|| self.local.stop[StopKind::SystemExit as usize].clone())
    }

    /// Lets `_x2.interrupt` signal this OS thread until [`Self::disarm_interrupt_kick`], so a
    /// blocking system call it makes with the GIL released fails with `EINTR` (ADR 0209).
    /// Does nothing on threads `_x2.interrupt` cannot target.
    pub fn arm_interrupt_kick(&self) {
        let Some(stop) = &self.local.stop[StopKind::KeyboardInterrupt as usize] else {
            return;
        };
        #[cfg(all(unix, not(target_os = "emscripten")))]
        stop.arm_kick();
        #[cfg(not(all(unix, not(target_os = "emscripten"))))]
        let _ = stop;
    }

    /// Ends [`Self::arm_interrupt_kick`].
    pub fn disarm_interrupt_kick(&self) {
        let Some(stop) = &self.local.stop[StopKind::KeyboardInterrupt as usize] else {
            return;
        };
        #[cfg(all(unix, not(target_os = "emscripten")))]
        stop.disarm_kick();
        #[cfg(not(all(unix, not(target_os = "emscripten"))))]
        let _ = stop;
    }

    /// Whether `_x2.interrupt` requested `KeyboardInterrupt` on this thread and the request
    /// was not delivered yet (ADR 0206).
    pub fn has_pending_interrupt(&self) -> bool {
        self.local.stop[StopKind::KeyboardInterrupt as usize]
            .as_ref()
            .is_some_and(|stop| stop.is_pending())
    }

    /// Consumes a pending [`Self::has_pending_interrupt`] request without raising it; whether
    /// there was one (`PyOS_InterruptOccurred`, ADR 0209).
    pub fn take_pending_interrupt(&mut self) -> bool {
        let taken = self.local.stop[StopKind::KeyboardInterrupt as usize]
            .as_ref()
            .is_some_and(|stop| stop.take());
        if taken && self.local.async_exc.is_none() && !self.has_pending_stop() {
            self.rt.th.clear_poll(Thread::POLL_ASYNC_EXC);
        }
        taken
    }

    /// The path of this interpreter's private working directory, or `None` when it uses the
    /// process's (ADRs 0207, 0208).
    #[cfg(unix)]
    pub fn private_cwd(&self) -> Option<&[u8]> {
        self.shared.get().private_cwd.as_ref().map(|cwd| &*cwd.path)
    }

    /// Makes `dir` this interpreter's private working directory: the calling thread enters it
    /// now, the interpreter's other threads at their next GIL take (ADR 0208).
    ///
    /// # Errors
    /// Entering `dir` failed (`EACCES`, `ENOTDIR`, on Linux `unshare`); nothing changed.
    #[cfg(unix)]
    pub fn set_private_cwd(&mut self, dir: crate::os_state::Directory) -> io::Result<()> {
        crate::os_state::install(&mut self.shared.get_mut().private_cwd, dir)
    }

    /// This interpreter's private environment, or `None` when it uses the process's
    /// (ADRs 0207, 0208).
    #[cfg(unix)]
    pub fn private_env(&self) -> Option<&crate::os_state::PrivateEnv> {
        self.shared.get().private_env.as_deref()
    }

    /// Makes `env` this interpreter's private environment, for its threads and the C code
    /// they run (ADR 0208).
    #[cfg(unix)]
    pub fn set_private_env(&mut self, env: crate::os_state::PrivateEnv) {
        let interpreter = self.shared.get_mut();
        if let Some(current) = &interpreter.private_env {
            current.replace(env);
            return;
        }
        interpreter.private_env = Some(Arc::new(env));
        crate::os_state::activate(
            interpreter.private_cwd.as_ref(),
            interpreter.private_env.as_ref(),
        );
    }

    /// Delivers `exception` (an instance) to be raised at this thread's next poll.
    pub fn request_async_exception(&mut self, exception: Value) {
        self.local.async_exc = exception;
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
        // SAFETY: the target is registered; its VM fields are idle or belong to this caller.
        unsafe {
            let dest = ThreadState::context(state.as_ptr());
            (*dest).local.async_exc = pending;
            if pending.is_none() {
                (*dest).rt.th.clear_poll(Thread::POLL_ASYNC_EXC);
            } else {
                (*dest).rt.th.request_poll(Thread::POLL_ASYNC_EXC);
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

    /// The addresses machine code making functions reads: the next function version
    /// ([`Self::new_function_version`]'s counter, a `u32`) and the function-watcher hook
    /// (a nullable function pointer: no watcher while it is null). Both live as long as the
    /// interpreter.
    pub fn function_creation_words(&mut self) -> (*mut u32, *const Option<function::FunctionWatchHook>) {
        let shared = self.shared.get_mut();
        (&raw mut shared.next_function_version, &raw const shared.function_watch_hook)
    }

    /// A fresh `Function.version` tag; 0 once the counter is exhausted ("never cache").
    pub const fn new_function_version(&mut self) -> u32 {
        // Never `u32::MAX` (`quicken::POISON`): after `u32::MAX - 1` every version is 0.
        let version = self.shared.get_mut().next_function_version;
        if likely(version != 0) {
            self.shared.get_mut().next_function_version = if version >= u32::MAX - 1 {
                cold_path();
                0
            } else {
                version + 1
            };
        }
        version
    }

    /// `sys.exception()`: the first non-`None` handled exception from the top down.
    pub const fn handled_exception(&self) -> Value {
        let mut entry = self.local.exc_top.get();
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
        unsafe { &*self.local.exc_top.get() }.value()
    }

    /// Replaces the top entry's value (`EXC_ENTER`, `EXC_LEAVE`).
    #[inline]
    pub fn set_top_handled(&self, value: Value) {
        // SAFETY: as above.
        unsafe { &*self.local.exc_top.get() }.set(&self.rt, value);
    }

    /// Links `entry` on top of the handled-exception stack (a generator starts running).
    ///
    /// # Safety
    /// `entry` is unlinked and stays at its address until [`Self::pop_handled`] unlinks it.
    #[inline(always)]
    pub unsafe fn push_handled(&self, entry: &ExcEntry) {
        entry.previous.set(self.local.exc_top.get());
        self.local.exc_top.set(entry);
    }

    /// Unlinks the top entry, which must be `entry` (a generator suspends or finishes).
    #[inline(always)]
    pub fn pop_handled(&self, entry: &ExcEntry) {
        debug_assert!(
            ptr::eq(self.local.exc_top.get(), entry),
            "handled-exception stack out of order"
        );
        self.local.exc_top.set(entry.previous.get());
        entry.previous.set(null());
    }

    /// Raises a stack overflow in `function`'s language when one more nested driver (F5)
    /// would exhaust the native stack budget. Callers check before pushing an `ENTRY` frame
    /// or resuming a generator from Rust, separately from the recursion limit.
    pub fn check_native_nesting(&mut self, function: Gc<function::Function>) -> PyResult<()> {
        self.rt.check_native_stack_with(" while calling a Python object", |rt| {
            function.code().has_flags(CodeFlags::JS).then(|| crate::js_runtime::raise_stack_overflow(rt))
        })
    }

    /// Makes `exception` (an instance) pending as an exception that is propagating rather
    /// than being raised anew: the unwinder records traceback entries for it but does not
    /// set its `__context__` (`RERAISE`, `throw()` into a generator).
    pub fn raise_propagating(&mut self, exception: Value) -> Raised {
        let raised = self.rt.raise_value(exception);
        self.rt.set_last_annotated(exception);
        raised
    }

    /// The exception the unwinder last chained ([`Self::raise_propagating`]).
    #[inline]
    pub const fn last_annotated(&self) -> Value {
        self.rt.last_annotated()
    }

    /// Records the exception the unwinder chained, or `None` once a handler took it.
    #[inline]
    pub const fn set_last_annotated(&mut self, exception: Value) {
        self.rt.set_last_annotated(exception);
    }

    /// `sys.get_asyncgen_hooks()`: `(firstiter, finalizer)`, each `None` when unset.
    #[inline]
    pub const fn asyncgen_hooks(&self) -> (Value, Value) {
        (self.local.asyncgen_firstiter, self.local.asyncgen_finalizer)
    }

    /// `sys.set_asyncgen_hooks()`: stores both hooks (the caller validated them and kept the
    /// current value of any argument not given).
    #[inline]
    pub const fn set_asyncgen_hooks(&mut self, firstiter: Value, finalizer: Value) {
        self.local.asyncgen_firstiter = firstiter;
        self.local.asyncgen_finalizer = finalizer;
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
            unsafe { &(*self.shared.get().threads.active()).states }
        } else {
            &self.shared.get().states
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
            unsafe { &mut (*self.shared.get_mut().threads.active()).states }
        } else {
            &mut self.shared.get_mut().states
        };
        if table.len() <= slot {
            table.resize(slot + 1, Value::UNBOUND);
        }
        table[slot] = value;
    }

    /// Installs the warnings machinery behind [`Self::warn`] (the builtins crate's `_warnings`),
    /// or removes it.
    pub const fn set_warning_hook(&mut self, hook: Option<WarningHook>) {
        self.shared.get_mut().warning_hook = hook;
    }

    /// Installs the audit machinery behind [`Self::audit`] (the builtins crate's
    /// `sys.audit`/`sys.addaudithook` runtime), or removes it.
    pub const fn set_audit_hook(&mut self, hook: Option<AuditHook>) {
        self.shared.get_mut().audit_hook = hook;
    }

    /// Records that an audit callback is installed and can observe imports.
    pub const fn mark_audit_callbacks(&mut self) {
        self.shared.get_mut().audit_callbacks = true;
    }

    /// Whether audit callbacks can observe imports.
    pub(crate) const fn has_audit_callbacks(&self) -> bool {
        self.shared.get().audit_callbacks
    }

    /// Installs the function-watcher dispatcher ([`function::notify`]), or removes it.
    pub const fn set_function_watch_hook(&mut self, hook: Option<function::FunctionWatchHook>) {
        self.shared.get_mut().function_watch_hook = hook;
    }

    /// The installed function-watcher dispatcher, if any.
    #[inline(always)]
    pub const fn function_watch_hook(&self) -> Option<function::FunctionWatchHook> {
        self.shared.get().function_watch_hook
    }

    /// The installed audit machinery, if any.
    #[inline]
    pub const fn audit_hook(&self) -> Option<AuditHook> {
        self.shared.get().audit_hook
    }

    /// Raises an audit event from Rust: CPython's `PySys_Audit(event, args)`. Without an
    /// installed hook nothing happens and the result is `Ok` (one load and one branch); `Err`
    /// means a hook raised (the exception is pending) and the caller handles it as CPython's
    /// caller does.
    #[inline]
    pub fn audit(&mut self, event: &str, args: &[Value]) -> PyResult<()> {
        match self.shared.get_mut().audit_hook {
            Some(hook) => hook(self, event, args),
            None => Ok(()),
        }
    }

    /// Installs the warnings machinery behind [`Self::warn_with_source`] (`_warnings.warn`
    /// with `source=`), or removes it.
    pub const fn set_sourced_warning_hook(&mut self, hook: Option<SourcedWarningHook>) {
        self.shared.get_mut().sourced_warning_hook = hook;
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
        match self.shared.get_mut().sourced_warning_hook {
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
        match self.shared.get_mut().warning_hook {
            Some(hook) => hook(self, category, message, stacklevel),
            None => Ok(()),
        }
    }

    /// Installs `contextvars`' `Context.run` entry points (ADR 0121): a `CALL_EX` of
    /// `Context.run` of a Python function then runs it as a `CONT_CONTEXT` frame of the
    /// caller's driver.
    pub const fn set_context_hooks(&mut self, hooks: crate::frame::ContextHooks) {
        self.shared.get_mut().context_hooks = Some(hooks);
    }

    /// `contextvars`' `Context.run` entry points, once installed.
    pub const fn context_hooks(&self) -> Option<crate::frame::ContextHooks> {
        self.shared.get().context_hooks
    }

    /// Installs the native asyncio's task-step protocol (`_asyncio`, ADR 0121): a
    /// `CALL_EX` of `Context.run` of a task step then resumes the coroutine in the caller's
    /// driver.
    pub const fn set_task_step_hooks(&mut self, hooks: crate::generator::TaskStepHooks) {
        self.shared.get_mut().task_step_hooks = Some(hooks);
    }

    /// The native asyncio's task-step protocol, once `_asyncio` installed it.
    pub const fn task_step_hooks(&self) -> Option<crate::generator::TaskStepHooks> {
        self.shared.get().task_step_hooks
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
        self.shared.get_mut().collection_hook = hook;
        self.shared.get_mut().collection_pending = None;
        self.shared.get_mut().collection_baseline = self.rt.heap().stats();
    }

    /// The statistics the previous hook call (or the hook's installation) saw: the start of
    /// the delta the current call reports.
    pub const fn collection_baseline(&self) -> &HeapStats {
        &self.shared.get().collection_baseline
    }

    /// Stops (`true`) or resumes (`false`) recording collections for the collection hook;
    /// collection itself is unaffected. `gc.collect()` brackets its explicit collection with
    /// it. A collection that happens while suppressed is never reported.
    pub const fn suppress_collection_notifications(&mut self, suppressed: bool) {
        self.local.collections_suppressed = suppressed;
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
        let suppressed = self.local.collections_suppressed;
        self.local.collections_suppressed = true;
        self.rt.heap_mut().collect_young_with_native_floor(floor);
        if self.shared.get_mut().collection_hook.is_some() {
            self.shared.get_mut().collection_baseline = self.rt.heap().stats();
        }
        self.local.collections_suppressed = suppressed;
        self.service_collector_queues()
    }

    /// Calls the collection hook with the recorded snapshot, if any.
    fn deliver_collections(&mut self) {
        let Some(hook) = self.shared.get_mut().collection_hook else {
            return;
        };
        let Some(snapshot) = self.shared.get_mut().collection_pending.take() else {
            return;
        };
        let suppressed = replace(&mut self.local.collections_suppressed, true);
        hook(self, &snapshot);
        self.local.collections_suppressed = suppressed;
        if self.rt.is_pending() {
            self.rt.clear_exception();
        }
        self.shared.get_mut().collection_baseline = snapshot;
    }

    /// Registers the CLI's one-shot profile writer for normal shutdown and `x2 test`'s
    /// fast exit. Unlike an exit hook, it must not run guest code.
    pub fn set_exit_profiles(&mut self, options: ProfileOptions, write: fn(&mut Self, ProfileOptions)) {
        self.exit_profiles = Some((options, write));
    }

    pub(crate) fn write_exit_profiles(&mut self) {
        if let Some((options, write)) = self.exit_profiles.take() {
            write(self, options);
        }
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
        self.shared.get_mut().exit_hooks.push(hook);
    }

    /// `sys.is_finalizing()`: true once [`crate::program::run_file`] has run the exit hooks,
    /// for the shutdown work after them (the finalisation of remaining objects).
    /// As in CPython 3.14.6, the exit hooks themselves (`atexit` callbacks) still see
    /// `False`.
    pub const fn is_finalizing(&self) -> bool {
        self.shared.get().finalizing
    }

    /// Marks the interpreter as finalizing (see [`Self::is_finalizing`]).
    pub(crate) const fn set_finalizing(&mut self) {
        self.shared.get_mut().finalizing = true;
    }

    /// Registers native-only cleanup to run when this thread is dropped.
    ///
    /// Teardown hooks run in reverse registration order, each once, from `Drop`, after any
    /// exit hooks that had not run yet and before anything is torn down, **even while a panic
    /// unwinds** (when exit hooks are skipped). They must not run Python, raise, or rely on the
    /// heap staying consistent: they exist to undo process-global registrations that point
    /// into this thread (a signal handler's pointer to the poll word, …).
    pub fn at_teardown(&mut self, hook: TeardownHook) {
        self.shared.get_mut().teardown_hooks.push(hook);
    }

    /// Runs and removes the exit hooks (see [`Self::at_exit`]), after the JavaScript host's
    /// final checkpoint: pending jobs still run while what the hooks tear down (Node-API envs
    /// and the functions addons made, the standard streams) is alive.
    pub fn run_exit_hooks(&mut self) {
        if !self.state(&crate::js_runtime::JS_BUILTINS_KEY).is_unbound() {
            crate::js_runtime::on_thread_exit(self);
        }
        while let Some(hook) = self.shared.get_mut().exit_hooks.pop() {
            hook(self);
            if self.rt.is_pending() {
                self.rt.clear_exception();
            }
        }
    }

    /// Registers the initialiser of native module `name` (replacing an earlier one). The table
    /// is Rust-only: the import system calls the entry when `name` is first imported.
    pub fn register_native_initializer(&mut self, name: &'static str, entry: NativeModule) {
        self.shared.get_mut().native_modules.insert(name, entry);
    }

    /// The initialiser registered for native module `name`.
    pub fn native_initializer(&self, name: &str) -> Option<NativeModule> {
        self.shared.get().native_modules.get(name).copied()
    }

    /// The names of the registered native modules in sorted order
    /// (`sys.builtin_module_names`).
    pub fn native_initializer_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.shared.get().native_modules.keys().copied()
    }

    /// Registers `ty` under `key` for this thread, replacing an earlier registration
    /// ([`crate::registry`]), except while a native module is initialized again
    /// ([`Self::init_native`]), which keeps the earlier type. Install functions call it once
    /// per type.
    pub fn register_type(&mut self, key: &'static TypeKey, ty: Gc<Type>) {
        let slot = key.assign_slot();
        if self.shared.get_mut().types.len() <= slot {
            self.shared.get_mut().types.resize(slot + 1, Value::NONE);
        }
        let earlier = self.shared.get_mut().types[slot];
        let value = ty.value(&self.rt);
        if self.shared.get_mut().native_reinit > 0 && !earlier.is_none() && earlier != value {
            // A module initialized again keeps the types its natives recognise older objects
            // by; `init_native` puts the kept type where the module exposes the new one.
            self.shared
                .get_mut()
                .superseded_types
                .extend([value, earlier]);
            return;
        }
        self.shared.get_mut().types[slot] = value;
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
        if !self.shared.get_mut().natives_initialized.contains(name) {
            let module = init(self)?;
            if let Some((&key, _)) = self.shared.get_mut().native_modules.get_key_value(name) {
                self.shared.get_mut().natives_initialized.insert(key);
            }
            return Ok(module);
        }
        let mark = self.shared.get_mut().superseded_types.len();
        self.shared.get_mut().native_reinit += 1;
        let result = init(self);
        self.shared.get_mut().native_reinit -= 1;
        let adopted =
            result.and_then(|module| self.adopt_kept_types(module, mark).map(|()| module));
        self.shared.get_mut().superseded_types.truncate(mark);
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
            let kept = self.shared.get_mut().superseded_types[mark..]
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
        self.shared.get().registered_type(key)
    }

    /// True when `value`'s type is exactly the type registered under `key` (false before the
    /// registration): the exactness check handlers and native methods use for these types.
    #[inline]
    pub fn is_registered_exact(&self, value: Value, key: &'static TypeKey) -> bool {
        self.registered_type(key)
            .is_some_and(|ty| self.rt.type_of(value) == ty)
    }

    /// Services the collector's queues (`POLL_WEAKREF`, gc.md "Design" (d)): the
    /// queued weak-reference callbacks first, then every queued finalizer, in queue order:
    /// generators, coroutines and async generators through [`generator::finalize`], every
    /// other object through `objects::finalize::finalize` (`__del__`, native resources).
    /// Finalizers report their own errors as unraisable; nothing is pending afterwards. Called
    /// by the poll service, by `gc.collect()` after its collection, and at exit. Must be called
    /// with no exception pending; a nested call returns at once (the outer one drains).
    pub fn service_collector_queues(&mut self) -> PyResult<()> {
        if self.shared.get().servicing_queues {
            return Ok(());
        }
        self.shared.get_mut().servicing_queues = true;
        self.shared
            .get_mut()
            .change_shared_poll(0, Thread::POLL_WEAKREF | Thread::POLL_QUEUES_DUE);
        self.shared.get_mut().queued_collections = 0;
        self.shared.get_mut().gc_frame = self.rt.th.base;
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
        self.shared.get_mut().servicing_queues = false;
        self.shared.get_mut().gc_frame = null_mut();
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
        self.local.driver_native_sp
    }

    /// The current driver floor, or null if a compiled trace could have roots below it.
    ///
    /// A non-null result does not certify a call path; the caller still must prove the
    /// driver-floor rooting invariant for the portion of the native stack it skips.
    pub fn untraced_driver_native_sp(&self) -> *const u8 {
        if self.jit_engine_ptr().is_some_and(|engine| {
            // SAFETY: the installed engine lives until this VM drops or replaces it.
            unsafe { engine.as_ref() }.has_running_trace()
        }) {
            null()
        } else {
            self.driver_native_sp()
        }
    }

    /// Replaces the driver floor, returning the previous one (`frame::run_nested`).
    pub(crate) const fn swap_driver_native_sp(&mut self, floor: *const u8) -> *const u8 {
        replace(&mut self.local.driver_native_sp, floor)
    }

    /// Installs the routine that flushes the standard streams (the I/O layer's
    /// `sys.stdout`/`sys.stderr` buffers), run at CPython's flush points by
    /// [`Self::flush_std_streams`].
    pub const fn set_flush_hook(&mut self, hook: Option<ExitHook>) {
        self.shared.get_mut().flush_hook = hook;
    }

    /// Registers the I/O layer's non-allocating test for the streams it protects for shutdown.
    pub const fn set_rooted_stdio_check(&mut self, check: fn(&Self, Value) -> bool) {
        self.shared.get_mut().rooted_stdio = Some(check);
    }

    /// Registers a module's test for its weak-reference callbacks that only prune its own
    /// containers (`_abc`'s caches): no code observes them once the interpreter exits, so they
    /// do not make [`Self::finalize_at_exit`] collect.
    pub const fn set_quiet_weak_callback_check(&mut self, check: fn(Value) -> bool) {
        self.shared.get_mut().quiet_weak_callback = Some(check);
    }

    /// Flushes the standard streams: the flush hook (if installed; an exception it leaves is
    /// discarded), then Rust's own stdout and stderr.
    pub fn flush_std_streams(&mut self) {
        if let Some(hook) = self.shared.get_mut().flush_hook {
            hook(self);
            if self.rt.is_pending() {
                self.rt.clear_exception();
            }
        }
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
    }

    fn needs_exit_collection(&self) -> bool {
        let config = self.config();
        if config.gc_stats
            || config.gc_stress
            || config.gc_verify
            || config.gc_at.is_some()
            || self.rt.capi_hooks().is_some()
        {
            return true;
        }
        // A reference without a callback, or with a quiet one, dies unobserved: no other code
        // runs after the collection unless a finalizer is due.
        let quiet = self.shared.get().quiet_weak_callback;
        objects::weakref::stats(&self.rt).queued != 0
            || objects::weakref::has_callbacks_except(&self.rt, |callback| {
                quiet.is_some_and(|check| check(callback))
            })
            || self.has_exit_finalizers()
    }

    /// Whether finalization is queued or registered for an object other than a stream the
    /// I/O layer protects for shutdown, which the exit stages flush and finalize last anyway.
    fn has_exit_finalizers(&self) -> bool {
        let rooted_stdio = self.shared.get().rooted_stdio;
        self.rt.heap().has_finalizers_except(|object| {
            rooted_stdio.is_some_and(|check| check(self, Value::heap(Kind::Obj, object.as_ptr())))
        })
    }

    /// Runs the finalizers due at interpreter exit (gc.md "Design" (d), CPython's
    /// `_PyGC_CollectNoFail` at shutdown): a full collection if there may be observable
    /// work, followed by its queues, then every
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
        if self.needs_exit_collection() {
            // As `gc.collect()`'s fixpoint: a chain of C references held by dying C objects
            // (a view holding its base) is released one level per pass.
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
        }
        let shared = self.shared.get();
        let staged = Gc::<module::Module>::downcast(shared.sys_module).is_some()
            || Gc::<Dict>::downcast(shared.builtins).is_some();
        // Stage one has nothing to order when only protected streams are registered: `sys`
        // reaches them, so it would keep them for the last stage.
        if self.has_exit_finalizers() {
            let order = self.exit_order();
            self.rt
                .heap_mut()
                .queue_exit_finalizers(&order.first, &order.roots, &order.fence);
            let _ = self.service_collector_queues();
        }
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
        let sys =
            Gc::<module::Module>::downcast(self.shared.get().sys_module).map(module::namespace);
        let builtins = Gc::<Dict>::downcast(self.shared.get().builtins);
        if let Some(modules) = Gc::<Dict>::downcast(self.shared.get().modules) {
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
        let Some(sys) =
            Gc::<module::Module>::downcast(self.shared.get_mut().sys_module).map(module::namespace)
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
    /// microseconds). Also reports whether a configured `--gc-at` trigger ran.
    pub fn print_gc_stats(&self) {
        if self.shared.get().config.gc_stats {
            let heap = self.rt.heap();
            let stats = heap.stats();
            eprintln!("{}", gc_stats_line(&stats));
            if let Some((ordinal, fired)) = heap.collect_at_status() {
                eprintln!(
                    "gc-at ordinal={ordinal} allocations={} fired={fired}",
                    stats.objects_allocated
                );
            }
        }
    }

    /// Services the poll bits (D5): see [`crate::slow::service_poll`].
    pub fn service_poll(&mut self) -> PyResult<()> {
        let bits = self.rt.th.pending_poll();
        // The weak-reference and collection bits are cleared by their services, and a
        // collection run here may raise them again. `POLL_REMOTE` waits for an eval-breaker
        // check ([`Self::service_eval_breaker`]); introspection waits for recording to end.
        self.rt.th.clear_poll(
            bits & !(Thread::POLL_WEAKREF
                | Thread::POLL_COLLECTED
                | Thread::POLL_ASYNC_EXC
                | Thread::POLL_REMOTE
                | Thread::POLL_PENDING_CALL
                | Thread::POLL_INTROSPECT),
        );
        if bits & Thread::POLL_CPU_PROFILE != 0 {
            let (base, pc) = (self.rt.th.base, self.rt.th.pc);
            // SAFETY: the running VM published its frames before entering this safepoint.
            unsafe { crate::cpu_profile::sample(self, base, pc, Charge::Running) };
        }
        if bits & Thread::POLL_STACK_SAMPLE != 0 {
            let (base, pc) = (self.rt.th.base, self.rt.th.pc);
            // SAFETY: as for the CPU sampler.
            unsafe { crate::stack_sampler::sample(self, base, pc) };
        }
        if bits & Thread::POLL_GC != 0 {
            self.shared.get_mut().change_shared_poll(0, Thread::POLL_GC);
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
                | (bits & (Thread::POLL_SIGNAL | Thread::POLL_PENDING_CALL))
        } else {
            0
        };
        if held != 0 {
            self.deferred_switches += 1;
        }
        if held & Thread::POLL_SIGNAL != 0 {
            self.rt.th.request_poll(Thread::POLL_SIGNAL);
        }
        let pending_calls = bits & Thread::POLL_PENDING_CALL != 0 && self.is_main_thread();
        let collector_work = self.rt.th.pending_poll() & Thread::POLL_WEAKREF != 0;
        if (held & Thread::POLL_WEAKREF == 0 && collector_work)
            || (pending_calls && (!recording || self.deferred_switches >= MAX_DEFERRED_SWITCHES))
        {
            self.shared
                .get_mut()
                .change_shared_poll(0, Thread::POLL_WEAKREF | Thread::POLL_QUEUES_DUE);
            // While `gc.disable()` is in effect no collector-driven Python code runs from a
            // poll, as in CPython where only collections run callbacks then:
            // `weakref.finalize._exitfunc` disables gc so callbacks cannot change its registry
            // while it iterates; queued work runs at `gc.enable()` (which re-raises the poll),
            // `gc.collect()` and exit. An activation already draining the queues (perhaps on
            // a thread parked inside a finalizer) drains what was queued since.
            if (pending_calls || self.rt.heap().automatic_collection())
                && !self.shared.get().servicing_queues
            {
                if pending_calls {
                    self.rt.th.clear_poll(Thread::POLL_PENDING_CALL);
                }
                self.service_collector_queues()?;
            } else {
                self.shared.get_mut().queued_collections = 0;
                self.rt.th.clear_poll(Thread::POLL_WEAKREF);
            }
        }
        if held & Thread::POLL_COLLECTED == 0
            && self.rt.th.pending_poll() & Thread::POLL_COLLECTED != 0
        {
            self.shared
                .get_mut()
                .change_shared_poll(0, Thread::POLL_COLLECTED);
            self.deliver_collections();
        }
        if bits & Thread::POLL_SIGNAL != 0
            && held & Thread::POLL_SIGNAL == 0
            && let Some(hook) = self.shared.get_mut().signal_hook
        {
            if self.is_main_thread() {
                hook(self)?;
            } else {
                // Python signal handlers run on the main thread only: hand it the GIL.
                let main = self.threads().main();
                if !main.is_null() {
                    // SAFETY: this GIL protects the registered main block.
                    unsafe {
                        (*(*main).thread()).request_poll(Thread::POLL_SIGNAL);
                        (*main).wake_signal();
                    }
                }
                self.yield_gil();
            }
        }
        let stress = self.shared.get_mut().config.thread_stress.is_some()
            && self.shared.get_mut().threads.several();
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
            self.rt.th.clear_poll(Thread::POLL_ASYNC_EXC);
            let exception = replace(&mut self.local.async_exc, Value::NONE);
            if let Some(class) = Gc::<Type>::downcast(exception) {
                if self.has_pending_stop() {
                    self.rt.th.request_poll(Thread::POLL_ASYNC_EXC);
                }
                // Posted by `post_async_exception`: instantiated here, without arguments.
                return Err(self.rt.raise_class(class, objects::ErrArg::Empty));
            }
            if !exception.is_none() {
                if self.has_pending_stop() {
                    self.rt.th.request_poll(Thread::POLL_ASYNC_EXC);
                }
                return Err(self.rt.raise_value(exception));
            }
            if self.local.stop[StopKind::SystemExit as usize]
                .as_ref()
                .is_some_and(|stop| stop.take())
            {
                let code = Value::int(1).expect("small int");
                return Err(self.rt.raise(Exc::SystemExit, objects::ErrArg::Value(code)));
            }
            if self.local.stop[StopKind::KeyboardInterrupt as usize]
                .as_ref()
                .is_some_and(|stop| stop.take())
            {
                return Err(self
                    .rt
                    .raise(Exc::KeyboardInterrupt, objects::ErrArg::Empty));
            }
        }
        if bits & Thread::POLL_INTROSPECT != 0
            && self.rt.th.pending_poll() & Thread::POLL_INTROSPECT != 0
            && !self.recording_now()
        {
            self.rt.th.clear_poll(Thread::POLL_INTROSPECT);
            if let Some(engine) = self.jit_engine_ptr() {
                // SAFETY: the registered engine lives as long as this interpreter.
                unsafe { engine.as_ref() }.service_introspect(self)?;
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
    /// [`MAX_DEFERRED_SWITCHES`]); another thread leaves it to the main thread, whose own block receives the notification.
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

impl Drop for Interpreter {
    fn drop(&mut self) {
        let active = self.threads.active();
        if !active.is_null() {
            // SAFETY: teardown owns the GIL and runs from the active registered block.
            let vm = unsafe { &mut *ThreadState::context(active) };
            if !thread::panicking() {
                vm.run_exit_hooks();
            }
            while let Some(hook) = vm.shared.get_mut().teardown_hooks.pop() {
                hook(vm);
            }
            crate::tracemalloc::stop(&mut vm.rt);
            vm.drop_jit_engine();
            // SAFETY: removing the source is allowed; the heap drops with the interpreter.
            unsafe { vm.rt.heap_mut().set_root_source(None) };
        }
        self.gil.retire();
        if gil::current_thread_state() == active && !active.is_null() {
            gil::set_current_thread_state(null_mut());
            gil::set_holds_gil(false);
        }
    }
}

impl fmt::Debug for VmThread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VmThread")
            .field("config", self.config())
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

/// The class name of the pending exception, for start-up errors.
fn pending_name(rt: &Rt) -> String {
    rt.exception_class().map_or_else(
        || "an unknown exception".to_owned(),
        |class| class.display_name().to_string(),
    )
}

/// Root source owned by the interpreter, disjoint from its heap.
struct VmRoots {
    interpreter: *mut Interpreter,
}

impl RootSource for VmRoots {
    fn report(&mut self, roots: &mut Roots<'_>) {
        let interpreter = self.interpreter;
        // SAFETY: the interpreter is live and the collector owns its GIL; none of these
        // field projections borrows the heap or another active execution context.
        unsafe {
            RtShared::report_roots((*interpreter).rt.get(), roots);
            roots.label(|_| "interpreter object roots".to_owned());
            let active = (*interpreter).threads.active();
            let engine = (*interpreter).jit;
            let margin = engine.map_or(0, |engine| engine.as_ref().stack_margin());
            report_threads(interpreter, active, roots, margin);
            roots.values(&[
                (*interpreter).builtins,
                (*interpreter).modules,
                (*interpreter).sys_module,
            ]);
            roots.values(&(*interpreter).types);
            roots.values(&(*interpreter).superseded_types);
            roots.values(&(*interpreter).states);
            roots.values(&(*interpreter).intrinsics);
            roots.values(&(*interpreter).common);
            roots
                .label(|_| "interpreter fields (modules, types, states, common values)".to_owned());
            if let Some(engine) = engine {
                let explicit = !active.is_null()
                    && (*ThreadState::context(active)).local.collections_suppressed;
                engine.as_ref().report_roots(roots, explicit);
                roots.label(|_| "the JIT engine".to_owned());
            }
        }
    }

    fn collection_finished(&mut self, stats: &HeapStats) {
        let interpreter = self.interpreter;
        // SAFETY: collections run only in the registered GIL holder's context.
        let vm = unsafe { ThreadState::context((*interpreter).threads.active()) };
        // SAFETY: as in `report`; the fields written are outside `Rt`, and the poll word is
        // atomic. Nothing here allocates or runs Python.
        unsafe {
            if (*interpreter).collection_hook.is_some() && !(*vm).local.collections_suppressed {
                (*interpreter).collection_pending = Some(*stats);
                (*interpreter).change_shared_poll(Thread::POLL_COLLECTED, 0);
            }
            if stats.finalizers_pending > 0 {
                (*vm).rt.th.request_poll(Thread::POLL_WEAKREF);
            }
            // JIT trace code does not leave for `POLL_WEAKREF` (docs/contracts/jit.md §10.5
            // "Determinism"): work it still waits for at the end of a further collection is
            // due everywhere.
            if (*vm).rt.th.pending_poll() & Thread::POLL_WEAKREF != 0 {
                if (*interpreter).pending_shared_poll & Thread::POLL_WEAKREF == 0 {
                    (*interpreter).change_shared_poll(Thread::POLL_WEAKREF, 0);
                }
                let waited = (*interpreter).queued_collections.saturating_add(1);
                (*interpreter).queued_collections = waited;
                if waited >= QUEUES_DUE_COLLECTIONS {
                    (*interpreter).change_shared_poll(Thread::POLL_QUEUES_DUE, 0);
                }
            }
        }
    }

    fn sweep_weak(&mut self, liveness: &Liveness<'_>) {
        // SAFETY: as in `report`; the interned-string table and the JIT engine's traces are
        // touched, neither allocates nor runs Python.
        unsafe {
            let vm = ThreadState::context((*self.interpreter).threads.active());
            Rt::sweep_weak(&raw mut (*vm).rt, liveness);
            if let Some(engine) = (*self.interpreter).jit {
                engine.as_ref().sweep_weak(liveness);
            }
        }
    }

    fn sweep_after_finalizers(&mut self, liveness: &Liveness<'_>) {
        // SAFETY: as in `report`; the C API's binding sweep neither allocates on the heap
        // nor runs Python.
        unsafe {
            let vm = ThreadState::context((*self.interpreter).threads.active());
            Rt::sweep_after_finalizers(&raw mut (*vm).rt, liveness);
        }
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
    let state = NonNull::new(vm.state).expect("a running thread state");
    let others = vm.threads().several();
    if others {
        vm.abort_recording("GIL released");
    }
    let forced = forced || (others && vm.config().thread_stress.is_some());
    // SAFETY: the running thread's state is registered; only its own thread writes
    // `park_low`, and collections read it only while the thread is parked.
    let previous = unsafe { replace(&mut (*state.as_ptr()).park_low, floor) };
    if let Some(engine) = vm.shared.get().jit {
        // SAFETY: the engine is registered, and only this thread holds the GIL.
        unsafe { engine.as_ref() }.park_thread(vm);
    }
    let gil = Arc::as_ptr(vm.gil());
    // SAFETY: the interpreter owns the GIL, and every other thread keeps its own reference,
    // so it outlives this thread's use.
    unsafe { (*gil).release(state.as_ptr(), forced) };
    (state, previous, gil)
}

/// The second half of a release point: re-takes the GIL, selects the same stable block again and restores the parked range [`release`] replaced.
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
        let resumed = VmThread::activate_thread(state);
        debug_assert_eq!(resumed, vm);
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

    /// Like [`Self::detach`], with `forced = true` so a waiting thread takes the GIL (and any
    /// joined C API lock) before this call returns (ADR 0205 handover).
    ///
    /// # Safety
    /// Same as [`Self::detach`].
    #[inline(never)]
    pub unsafe fn detach_forced(vm: *mut Self, floor: usize) -> Detached {
        // SAFETY: caller contract.
        let (state, previous, gil) = unsafe { release(vm, floor, true) };
        Detached {
            state,
            previous,
            gil,
        }
    }

    /// The second half (`PyEval_RestoreThread`): takes the GIL back for the state that
    /// [`Self::detach`] released and resumes its same context.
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

/// Reports the stable value stacks and local roots of every attached or starting block, and
/// the execution contexts suspended on each (ADR 0179).
///
/// # Safety
/// The interpreter is live and collecting; parked ranges are frozen up to their stack bases.
unsafe fn report_threads(
    interpreter: *mut Interpreter,
    active: *mut ThreadState,
    roots: &mut Roots<'_>,
    margin: usize,
) {
    // SAFETY: the caller guarantees a live registry that cannot change during collection.
    let mut state = unsafe { (*interpreter).threads.head() };
    // The option is per-interpreter and immutable; parked threads and orphaned
    // execution stacks must follow the same policy as the running thread.
    let js_liveness = !unsafe { (*interpreter).config.js_keep_dead_locals };
    while !state.is_null() {
        // SAFETY: registered contexts and their published root lists remain live.
        unsafe {
            let vm = ThreadState::context(state);
            (*state).report_own(roots);
            Rt::report_local_roots(&raw const (*vm).rt, roots);
            frame::report_stack(&raw mut (*vm).rt.th, roots, margin, js_liveness);
            (*vm).local.report(roots);
            roots.label(|_| format!("thread state {state:p}"));
            (*state).report_contexts(roots, margin, js_liveness);
            let low = (*state).park_low;
            if state != active && low != 0 {
                roots.conservative(low..(*state).stack_base);
            }
            state = (*state).next();
        }
    }
    // SAFETY: orphaned execution contexts stay live and listed until their owners free them,
    // which needs the GIL the collecting thread holds; their value stacks stay mapped.
    let mut orphan = unsafe { (*interpreter).threads.orphans() };
    while !orphan.is_null() {
        // SAFETY: as above.
        unsafe {
            (*orphan).report(roots, margin, js_liveness);
            orphan = (*orphan).next_suspended();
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
    // SAFETY: the hook is installed only on runtimes that `Interpreter::new` embeds.
    let vm = unsafe { VmThread::from_rt(rt) };
    import::import_module(vm, name)
}

/// The runtime's generator `next` hook (`container::next` on a generator, CPython's
/// `gen_iternext`): resumes it directly ([`generator::send`] with `None`), without the native
/// `__next__` call path. A yield is `Some(item)`; a return of `None` is `None` with no
/// exception; a return of another value raises `StopIteration(value)`.
fn generator_next_hook(rt: &mut Rt, iterator: Value) -> PyResult<Option<Value>> {
    // SAFETY: the hook is installed only on runtimes that `Interpreter::new` embeds.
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

/// The runtime's [`objects::runtime::CallWindowFloor`]: the innermost untraced driver floor.
fn call_window_floor(rt: &Rt) -> *const u8 {
    // SAFETY: every runtime this crate installs the hook on is the `rt` of a live VmThread,
    // only read here.
    unsafe { VmThread::from_rt_ref(rt) }.untraced_driver_native_sp()
}

/// The runtime's unraisable hook: an exception the objects crate cannot propagate (a
/// `__release_buffer__` error, …) goes through [`traceback::report_unraisable_exception`],
/// so `sys.unraisablehook` or CPython's default output reports it.
fn unraisable_hook(rt: &mut Rt, exception: Value, object: Value, message: &str) {
    // SAFETY: the hook is installed only on runtimes that `Interpreter::new` embeds.
    let vm = unsafe { VmThread::from_rt(rt) };
    traceback::report_unraisable_exception(vm, exception, object, message);
}

/// The runtime's call hook (objects-api §2.1): Python functions run in this interpreter
/// through a nested `ENTRY` frame; every other callable goes to `objects::call::call`, which
/// sends Python functions back here, so neither side loops.
fn call_hook(rt: &mut Rt, callable: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    if callable.is_func() {
        // SAFETY: the hook is installed only on runtimes that `Interpreter::new` embeds.
        let vm = unsafe { VmThread::from_rt(rt) };
        return call_python(vm, callable, args, kwnames);
    }
    call::call(rt, callable, args, kwnames)
}
