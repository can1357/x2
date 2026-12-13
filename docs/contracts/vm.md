# The `vm` crate: interpreter contract

Covers frames, calls and exceptions, code objects and caches, dispatch and the room for a JIT
as implemented in `crates/vm`, and the seven groups of handlers and builtins (§15). Read together with
[abi.md](abi.md) (values, instruction words, `St`, `Ctl`, the opcode table),
[codegen.md](codegen.md) Part 1 (what every opcode does; H1–H6), [objects-api.md](objects-api.md)
(the runtime `Rt`, error model, protocols) and [gc.md](gc.md). You should not need to open
`crates/vm/src` to code against this page. §17 lists the decisions this page makes.

Contents: §1 map · §2 the thread state · §3 frames and the recursion depth · §4 writing a
handler · §5 the slow-path guide · §6 WIDE · §7 routing and the drivers · §8 calls · §9 the
unwinder · §10 generators · §11 runtime objects · §12 tracebacks and frame objects · §13
rooting rules · §14 running a program · §15 handler groups · §16 opcodes by group · §17
decisions.

## 1. Crate map

| Module | Public | Content |
|---|---|---|
| `state` | yes | `VmThread`, `VmConfig`, `Driver`, `Quicken`, `StartError`, `ExcEntry`, `SignalHook` (re-exported at the root) |
| `frame` | yes | header words, frame tops, `enter_py`, `return_from`, `push_entry`/`pop_entry`/`run_nested`, depth accounting |
| `call` | yes | call paths from handlers and from Rust, the binder, generator creation, the call hook |
| `unwind` | yes | `unwind`, `reraise` |
| `generator` | yes | the three generator families, `GEN` frames, `send`/`throw`/`close`/`finalize` |
| `code`, `function`, `cell`, `module` | yes | runtime object families |
| `traceback` | yes | `traceback`/`frame` objects, exception printing |
| `program` | yes | `x2 FILE.py` |
| `operand` | yes | `Operands`, `Narrow`, `WideOps` |
| `native` | yes | `NativeInit`, `NativePhase`, `NativeModule`: entries of the native-module initialiser table (§2) |
| `registry` | yes | `TypeKey`, `StateKey` (re-exported at the root): the per-thread registries of types created after bootstrap and of native-module state (§2.1) |
| `slow` | yes | `slow!` & co. (crate-internal macros), shared slow paths, `truth_to_abi` |
| `hot` | yes | hot counters: `HotState`, `DEFAULT_HOT_LOOP`/`DEFAULT_HOT_FUNC`, `loop_slots`, `tick_loop`/`tick_entry`, `service`, `count_entry!` ([jit.md](jit.md) §2) |
| `record` | yes | the `--record` trace recorder: `Recorder`, `before`/`after`, `FORMAT_LINE`, `MAX_INSTRUCTIONS`, `MAX_DEPTH` ([jit.md](jit.md) §5) |
| `dispatch`, `ops`, `scratch`, `stack` | no | drivers and tables (`THREADED`, `STEPPING`, `COUNTING`, `STRESS`, `RECORDING`, `TRACING`); handler bodies; rooted scratch slots; the stack mapping |

Handler groups add private modules under `src/ops/` and public modules under `src/` (§15).

## 2. The thread state

```rust
#[repr(C)] pub struct VmThread { pub rt: Rt, /* private */ }
```

The `*mut Thread` received by handlers and slow paths carries links to its runtime and VM
context. A slow path takes **one** of `Rt::from_thread(th)` and `VmThread::from_thread(th)`,
never both; with a `&mut VmThread` use `vm.rt` for the runtime.

| Item | Meaning |
|---|---|
| `Interpreter::new(config: VmConfig) -> Result<Box<Interpreter>, StartError>` | Places the interpreter and its main block, installs the GC root source and bootstraps types. `main_context_mut()` borrows the initial executing `VmThread` under the GIL. |
| `unsafe VmThread::from_thread<'a>(th: *mut Thread) -> &'a mut VmThread` | The linked VM context, exclusively borrowed. `from_thread_ref` borrows it for reading; `from_thread_ptr` returns a raw pointer. |
| `unsafe VmThread::from_rt(rt: &mut Rt) -> &mut VmThread` | For code that receives `&mut Rt` (native methods of vm types, the hook). |
| `vm.thread_ptr() -> *mut Thread` | The pointer to hand to drivers and slow paths. |
| `vm.config() -> &VmConfig` | Start-up settings. |
| `vm.set_dispatch(&mut self, table: &[Entry; 256])` | Replaces the threaded dispatch table (D6). |
| `vm.refresh_dispatch()` (crate), `vm.set_tracing(on)` (crate) | Install the table and `match` key the thread's modes ask for: tracing, recording, then the configured mode ([jit.md](jit.md) §3). |
| `vm.hot_trips(&self) -> (u64, u64)`, `vm.set_record_file(&mut self, path: &str) -> PyResult<()>`, `vm.take_recording(&mut self) -> String` | Hot-counter trips `(loop, entry)`; the `--record=FILE` output (created at once, `OSError` on failure); the `Record::Buffer` text so far ([jit.md](jit.md) §2, §5). |
| `vm.load_code(&mut self, unit: &CodeUnit) -> PyResult<Gc<Code>>`; `code::load_owned(vm, unit: CodeUnit)` | §11.1: loads the root without a cache blob and defers child units (`load_code` copies them; `load_owned` keeps the caller's, the form for freshly compiled code). |
| `vm.load_blob(&mut self, blob: compiler::cache::Blob) -> PyResult<Gc<Code>>` | §11.1: takes ownership of an indexed blob, loads its root and leaves child units deferred. |
| `vm.install_methods(&mut self, builtin: BuiltinType, methods: &'static [MethodDef]) -> PyResult<()>` | Adds entries to a builtin type's namespace (via `descr::from_method_def`) and refreshes its slots and version. How packages give `function`, `code`, `cell`, `module`, `generator`, … their Python-visible attributes. |
| `vm.builtins()` / `vm.set_builtins(dict: Value)` | The interpreter's `builtins` dict (`None` until G installs it). |
| `vm.modules()` / `vm.set_modules(dict: Value)` | `sys.modules` (`None` until G installs it). |
| `vm.sys_module() -> Value` / `vm.set_sys_module(&mut self, module: Value)` | The canonical `sys` module (`None` until G installs it; rooted): `print`, `input` and the `sys` internals reach `sys` through it, never through `sys.modules['sys']`, which Python code may delete or replace. |
| `vm.register_native_initializer(&mut self, name: &'static str, entry: NativeModule)`, `vm.native_initializer(&self, name: &str) -> Option<NativeModule>`, `vm.native_initializer_names(&self) -> impl Iterator<Item = &'static str> + '_` | Rust-only per-thread table of native-module initialisers (a `BTreeMap`, no GC values, never visible to Python): the import system creates a registered module on first import; the names come out sorted (`sys.builtin_module_names`). Re-registering a name replaces the entry. Types in `vm::native`: `pub type NativeInit = fn(&mut VmThread) -> PyResult<Value>`, `pub enum NativePhase { Single, Multi }` (`Copy`), `pub struct NativeModule { pub init: NativeInit, pub phase: NativePhase }` (`Copy`). |
| `vm.intrinsic(Intrinsic) -> Value` / `vm.set_intrinsic(Intrinsic, Value)` | Objects for `Constant::Intrinsic`; `UNBOUND` until installed (loading code that needs a missing one raises `SystemError: x2: intrinsic X is not installed`). `StopAsyncIteration` is pre-installed. |
| `vm.common_const(CommonConst) -> Value` / `vm.set_common_const(..)` | `LOAD_COMMON_CONST`; `AssertionError`, `NotImplementedError`, `tuple` pre-installed; G installs `all`, `any`. |
| `vm.set_signal_hook(Option<SignalHook>)`, `vm.request_async_exception(Value)` | What a poll services (§5.4). `SignalHook = fn(&mut VmThread) -> PyResult<()>`. |
| `vm.set_stop_request(Option<Arc<AtomicBool>>)` | This thread's stop request (ADR 0194, `Worker.terminate`): another OS thread sets the flag and raises `POLL_ASYNC_EXC` on this thread's poll word; the next poll raises `SystemExit(1)` (§5.4). |
| `vm.post_async_exception(ident: u64, Option<Value>) -> bool` | CPython's `PyThreadState_SetAsyncExc`: posts to the registered thread with that `_thread.get_ident()` (running or parked; the target keeps it in its own word); false when none has it. At the target's next poll a `BaseException` class is instantiated without arguments, `None` (C NULL) withdraws the post, anything else raises `SystemError` "_PyErr_SetObject: exception %R is not a BaseException subclass" (formatted when posting). May run Python (`repr`). |
| `pub type WarningHook = fn(&mut VmThread, Value, &str, usize) -> PyResult<()>`; `vm.set_warning_hook(&mut self, hook: Option<WarningHook>)`; `vm.warn(&mut self, category: Value, message: &str, stacklevel: usize) -> PyResult<()>` | `PyErr_WarnEx` from Rust. The builtins crate installs `_warnings.warn`; without a hook `warn` does nothing and returns `Ok`. `stacklevel` 1 = the innermost Python frame (`python_frames`). `Err` = an `error` filter turned it into an exception, now pending: the caller propagates it, or, where CPython's caller cannot fail (finalizers), reports it as unraisable. Every warning the vm and its packages issue goes through `warn`. |
| `pub type AuditHook = fn(&mut VmThread, &str, &[Value]) -> PyResult<()>`; `vm.set_audit_hook(&mut self, hook: Option<AuditHook>)`; `vm.audit(&mut self, event: &str, args: &[Value]) -> PyResult<()>` | `PySys_Audit` from Rust; the builtins crate installs its `sys.audit` runtime (never looked up through the mutable `sys.audit` attribute). No hook → `Ok` (one load and one branch). `Err` = an audit hook raised (pending). Foundation events: `sys.excepthook` `(hook or None, type, value, traceback)` before the uncaught-exception hook (§14; an audit `RuntimeError` silences the report, other errors are reported as `Exception ignored in audit hook`); `sys.unraisablehook` `(hook, UnraisableHookArgs)` before any set unraisable hook, the default included (§12; an audit error is written with the default output under `Exception ignored in audit hook`). Other events (`import`, …) are emitted by their owners through `vm.audit`. |
| `pub type CollectionHook = fn(&mut VmThread, &gc::HeapStats)`; `vm.set_collection_hook(&mut self, hook: Option<CollectionHook>)`; `vm.collection_baseline(&self) -> &HeapStats`; `vm.suppress_collection_notifications(&mut self, suppressed: bool)` | `gc.callbacks` for automatic collections (§5.4). The root source's `collection_finished` records a snapshot and raises `Thread::POLL_COLLECTED` (no allocation, no Python); the next poll calls the hook with the latest cumulative snapshot, no exception pending, recording suppressed during the call. Collections between two polls coalesce: the delta is `snapshot - collection_baseline()` (the baseline moves to the snapshot after the call). Installing baselines the current statistics. Suppression gates the recording only (`gc.collect()` brackets its explicit collection with it). The hook reports its own errors; leftovers are discarded. |
| `vm.is_finalizing(&self) -> bool` | `sys.is_finalizing()` (§14). |
| `vm.service_collector_queues(&mut self) -> PyResult<()>` | The collector's queues (`POLL_WEAKREF`, gc.md (d)): weak-reference callbacks, then every queued finalizer in queue order (generator family → `generator::finalize`; everything else → `objects::finalize::finalize`: `__del__`, buffers, files), draining work queued meanwhile; re-entrant calls return at once. Called by the poll service, by `gc.collect()` after collecting, and at exit. Registration: coroutines at creation; generators at their first suspension inside a try/with/finally (a handler covers the `YIELD`); async generators at their first suspension; objects registers instances of classes with `__del__` and buffer exporters. |
| `vm.finalize_at_exit(&mut self)` | `collect()`, service, `queue_all_finalizers()`, service (§14). |
| `vm.set_flush_hook(&mut self, hook: Option<ExitHook>)`, `vm.flush_std_streams(&mut self)` | The I/O layer's standard-stream flush, run last at exit (§14) and wherever CPython flushes. |
| `vm.driver_native_sp(&self) -> *const u8` | The innermost driver's native-stack floor for explicit `gc.collect()` (§13). |
| `VmConfig.gc_at` (`--gc-at=N`) | `HeapConfig.collect_at`: one full collection at an absolute heap allocation ordinal instead of normal pacing ([gc.md](gc.md#collection-triggers)). |
| `VmConfig.gc_verify` (`--gc-verify`) | `HeapConfig.verify`: verify around every collection step. |
| `VmConfig.gc_stats` (`--gc-stats`), `vm.print_gc_stats(&self)`, `state::gc_stats_line(&HeapStats) -> String` | At exit, after the final flush and next to the `--cache-stats` report, one stderr line the harness parses: `gc-stats minor=N major=N slices=N promoted=N peak_committed_bytes=N max_pause_us=N total_pause_us=N pause_histogram=N,N,…` (decimal integers from `HeapStats`; histogram bucket `i` counts pauses of `2**i` to `2**(i+1)` µs). If `--gc-at` is also set, a separate `gc-at ordinal=N allocations=M fired=true\|false` line gives the configured ordinal, total allocations at exit, and whether the scheduled collection ran. |
| runtime hooks installed by `VmThread::new` | The call hook (§8) and the import hook `Rt::set_import_hook`: `rt.import_module(name)` imports through `import::import_name(vm, name, {}, None, (), 0)` and returns `sys.modules[name]` (`KeyError: name` when absent), CPython's `PyImport_Import`. The unraisable hook `Rt::set_unraisable_hook`: the objects crate's unreportable errors go through `traceback::report_unraisable_exception` (§12). The weak-reference callback hook (`Rt::set_weakref_callback`) is installed by the builtins crate's `_weakref` module, not by the vm. |
| `vm.new_function_version() -> u32` | Fresh `Function.version` (0 = exhausted, never cache). |
| `vm.handled_exception() -> Value` | `sys.exception()`: first non-`None` entry of the handled-exception stack from the top. |
| `vm.top_handled() -> Value`, `vm.set_top_handled(&self, Value)` | The top entry (`EXC_ENTER` saves it, `EXC_LEAVE` restores it). |
| `unsafe vm.push_handled(&self, &ExcEntry)`, `vm.pop_handled(&self, &ExcEntry)` | Generator entries (the generator module does this). |
| `vm.check_native_nesting() -> PyResult<()>` | Native-stack budget check before a nested driver (F5). |
| `vm.raise_propagating(&mut self, exception: Value) -> Raised` | Makes an instance pending **without** `__context__` chaining at the next unwinder step (§9). |
| `vm.last_annotated()`, `vm.set_last_annotated(Value)` | The unwinder's chaining memory (§9). |
| `vm.asyncgen_hooks() -> (Value, Value)`, `vm.set_asyncgen_hooks(&mut self, firstiter: Value, finalizer: Value)` | `sys.get_asyncgen_hooks()`/`set_asyncgen_hooks()` storage (both `None` initially; rooted). The caller validates (callable or `None`) and keeps the current value of an argument not given. |
| `vm.register_type(&mut self, key: &'static TypeKey, ty: Gc<Type>)`, `vm.registered_type(&self, key: &'static TypeKey) -> Option<Gc<Type>>`, `vm.is_registered_exact(&self, value: Value, key: &'static TypeKey) -> bool` | The type registry (§2.1). |
| `vm.init_native(&mut self, name: &str, init: NativeInit) -> PyResult<Value>` | Runs a native module initializer (`create_builtin`). A repeated run in the same interpreter (re-import after `del sys.modules[name]`) gives a fresh module whose `TypeKey` types are the ones registered first (`register_type` keeps them while it runs), so older objects keep their kind (ADR 0115). |
| `vm.service_poll() -> PyResult<()>` | §5.4. |

`VmConfig { driver: Driver, step_reenter: bool, gc_stress: bool, quicken: Quicken, hot: bool,
hot_loop: u16, hot_func: u16, record: Record, hash_seed:
Option<u64>, recursion_limit: u32, native_stack_bytes: usize, stack_bytes: usize }`, `Default`
(threaded driver, 1000, 6 MiB native budget, 64 MiB value stack). `Driver { Threaded, Match }`.
`Quicken { On, Off, DeoptStress }` selects quickening (caches.md). `Record { Off, Stderr, File, Buffer }` (`--record[=FILE]`, jit.md §5); `hot`/`hot_loop`/`hot_func` are `--no-hot`, `--hot-loop=N`, `--hot-func=N` (defaults on, 1000, 3000; jit.md §2). `StartError { Stack(io::Error),
Heap(HeapError), Bootstrap(String) }` (`Display`, `Error`).

**Handled-exception stack** (codegen.md §1.2). `ExcEntry` (`value()`, `set(&self, rt, v)`,
`clear()`, `set_owner(NonNull<GcHeader>)`, `ExcEntry::unlinked()`): each thread state owns its
bottom entry; a running generator links its own entry on top and unlinks it when it suspends or
finishes.

### 2.2 Thread states, the GIL and release points (ADR 0088, docs/design/threads.md)

`Interpreter` owns the shared heap, registries, engine and GIL. Every OS-thread attachment
owns a stable `threads::ThreadState` with its actual ABI `Thread`, `RtLocal` and VM-local
fields, value stack, bottom exception, identity, thread dict and keys. A GIL hand-off selects
that block without exchanging fields. The thread's poll word and cached recursion limit are
directly readable at their ABI offsets. See ADR 0173 and design §3.

| Item | Meaning |
|---|---|
| `vm.threads() -> &Threads`, `vm.register_thread(Box<ThreadState>) -> NonNull<ThreadState>`, `unsafe VmThread::activate_thread(NonNull<ThreadState>)` | The registry and the hand-off (design §3). |
| `vm.gil() -> &Arc<gil::Gil>` | The GIL (`take`/`release`, switch interval, finalizing; design §4). |
| `vm.allow_threads(blocking)` | Runs a closure with the GIL released (`Py_BEGIN_ALLOW_THREADS`): the closure touches no heap object, `Value`, interpreter field or reference count, allocates nothing on the heap and raises nothing; for the caller the call is a GC point and may run any Python (rules R0–R7, design §5.1). |
| `vm.park(key: Option<usize>, deadline: Option<Instant>) -> gil::Wait`, `vm.unpark_one(key) -> bool`, `vm.unpark_all(key) -> usize` | x2's own blocking waits (locks, joins, queues, the import locks, `time.sleep`): wait on the running thread's word with the GIL released until woken on `key`, the deadline, or (main thread) a signal (`Wait::Interrupted`: call `service_poll`). Callers re-check their condition after every return. |
| `threads::spawn(vm, main: ThreadMain, boot: [Value; 4], stack_size) -> io::Result<u64>` | Starts an OS thread that runs `main(vm, boot)` under the GIL, then its exit hooks; returns its ident. |
| `vm.is_main_thread()`, `vm.has_other_threads()`, `vm.thread_serial()`, `vm.main_thread_ident()`, `vm.is_thread_ident(u64)`, `vm.thread_dict()`, `vm.existing_thread_dict()`, `vm.add_thread_exit_hook(fn(&mut VmThread))` | Thread queries; the per-thread dict (`PyThreadState_GetDict`); cleanup every thread runs before it ends (`_thread` clears its `_local` dicts). |
| `StateKey::is_per_thread()` | Keys named in `registry::PER_THREAD` (`contextvars.context`, `contextvars.capi_previous`, `traceback.live_frames`, `traceback.cont_frame_objects`, `import.lazy_resolving`) keep one value per thread. |

**Execution contexts (`vm::exec`, ADR 0179).** A block can run several Python executions
one at a time (greenlet): `exec::ExecContext` holds one suspended execution, and
`exec::switch(vm, save_into, restore_from)` exchanges the *swap set* — the ABI thread's `pc`,
`base`, `depth`, value-stack bounds and mark and both root lists
(`Thread::exchange_execution`), `VmLocal`'s handled-exception top, driver floor,
recording-suspension count and JIT stepping flag, the per-thread `exec::CURRENT_CONTEXT`
(`contextvars.context`), and the trace layer's shadow stack (`trace::ExecTrace`: the shadow
frames and their `trace.roots` slots; one saved while stepping was off is rebuilt before the
next event). Everything else stays per thread, as in CPython's shared
`PyThreadState`: the pending exception and `last_annotated`, the async exception, tracing, the
thread dict, the other per-thread keys (one `traceback.live_frames` registry ordered by address
serves every value stack of the block; `traceback::release_frame_object` ignores entries above
the running stack's end), and the C API record. The thread's own execution is no context: an
idle context takes it over as the save side of a switch and gives it back when restored; every
other execution runs on its context's own value stack (`EXEC_STACK_BYTES`, 8 MiB plus a guard
page, taken when it starts), above its own bottom `ExcEntry`, starting at its creator's depth.
Those stacks come from a process-wide `stack::StackPool` (at most `EXEC_STACK_POOL_REGIONS`,
1024, free ones): freeing a context gives its stack back cleaned — every slot below its
high-water mark plus the JIT's stack margin zeroed (in place up to `POOL_RESIDENT_BYTES`,
64 KiB, else all its pages released: Linux `MADV_DONTNEED`, macOS a `MAP_FIXED` remap), the
rest already zero or `None` by F1 — or unmaps it when the pool is full. A reused stack thus
holds only zero bits and `None`, its bottom sentinel zero, as a fresh one does. Threads with
the default value stack (`THREAD_STACK_BYTES`, 16 MiB) take theirs from a second pool
(`threads::THREAD_STACKS`, at most 16 free): a thread that ends gives its stack back the same
way, under the GIL after its block retires (its frames detached), before it releases the GIL
for good; other sizes are mapped and unmapped per thread. Every value
stack's guard page (`stack::StackRegion`) is a guard marker on Linux 6.13+
(`madvise(MADV_GUARD_INSTALL)`, probed by the first reservation; the stack stays one map entry)
and a `PROT_NONE` page otherwise (any `madvise` error, other systems: two map entries); either
faults on access and survives the pool's cleaning. A switch
aborts a JIT or `--record` recording and starts a new thread-switch epoch (C API call marks);
it never touches the native stack, which the
caller moves. `switch(vm, None, ctx)` ends the running context's execution (no frames left)
and frees it; `exec::free` drops a suspended execution without unwinding, ending the liveness
of its frame objects first (`traceback::detach_frame_objects`). A block leaving the registry
orphans its contexts; those holding a suspended execution on their own stack join
`Threads::orphans` (still reported, `exec::frame` gives live frame objects for them) until
freed. `threads::finish`: a thread ending with suspended contexts first runs at most two
collections plus queue services, so the greenlets it dropped are killed in their thread.
`vm.hold_while_running(ptr, release)` / `vm.unhold()`: a native call records a reference it owns
until it returns with the running context (nothing while the thread's own execution runs);
`exec::free` releases those of a dropped execution, whose calls never return. `exec::frame` makes `gr_frame` (live frame object on the
same block, a detached copy on another), `exec::context`/`set_context` read and write a
suspended execution's `contextvars` context. Roots: gc.md "Suspended execution contexts".

Safepoints hand the GIL over (`Thread::POLL_GIL`, §5.4): backward jumps, `SEND`, and
entry-counter trips (`ENTER` reads no poll word; counters re-arm, so recursion-only code trips
periodically and `hot::service` services the poll bits). Python signal handlers run on the main
thread only. `VmConfig.thread_stack_bytes` (16 MiB) is the value stack of every thread after
the first; `VmConfig.thread_stress` (`--thread-stress[=SEED]`) hands the GIL over at every
safepoint and release point while several threads exist.

### 2.1 The registries (`vm::TypeKey`, `vm::StateKey`, `vm::registry`)

Every type created after bootstrap — by the vm itself, by a handler group or by another
crate — that code needs again later (to make instances, for exactness checks) is registered
per thread under a `TypeKey`, a `static` declared next to the code that creates the type. This
is the only mechanism for such types; no group adds its own fields to `VmThread`.

```rust
pub struct TypeKey { /* name, process-wide slot */ }
impl TypeKey {
    pub const fn new(name: &'static str) -> Self;   // name: the type's __qualname__, for diagnostics
    pub const fn name(&self) -> &'static str;
}
// in the owning module:
pub static COROUTINE_WRAPPER: TypeKey = TypeKey::new("coroutine_wrapper");
// install (once per thread, after typeops::new_static_type):
vm.register_type(&COROUTINE_WRAPPER, ty);
// later, O(1): one atomic load + one indexed load
let ty: Gc<Type> = vm.registered_type(&COROUTINE_WRAPPER).expect("coro::install ran");
if vm.is_registered_exact(value, &COROUTINE_WRAPPER) { … }   // type(value) is exactly it
```

A key receives a process-wide slot number on its first registration (any thread); each
`VmThread` stores its own type object at that slot, so keys from any crate coexist and two
interpreters in one process stay independent. Registering again replaces the type. The table
is a GC root, so a registered type lives as long as the thread. Native methods that receive
`&mut Rt` reach the registry through `VmThread::from_rt(rt)`. Keys defined by the foundation:
`traceback::TRACEBACK_TYPE`, `traceback::FRAME_TYPE`, `traceback::UNRAISABLE_HOOK_ARGS_TYPE`.

**Native-module state.** The same scheme holds the values a native module keeps per
interpreter outside its module object (the current `contextvars` context, a `warnings` filter
cache, …); it is the only way to do so — no module adds fields or accessors to `VmThread`
(the existing dedicated accessors — builtins, modules, `sys_module`, async-generator hooks —
stay for the hot paths that use them):

```rust
pub struct StateKey { /* name, process-wide slot (numbered separately from TypeKey) */ }
impl StateKey {
    pub const fn new(name: &'static str) -> Self;   // name: "module.purpose", for diagnostics
    pub const fn name(&self) -> &'static str;
}
pub static CURRENT_CONTEXT: StateKey = StateKey::new("_contextvars.current");
vm.set_state(&CURRENT_CONTEXT, context);            // fn set_state(&mut self, key: &'static StateKey, value: Value)
let context = vm.state(&CURRENT_CONTEXT);           // fn state(&self, key: &'static StateKey) -> Value, O(1)
```

`state` returns `Value::UNBOUND` until the thread stored a value (so `None` stays a legal
stored value); check `is_unbound()` and never hand `UNBOUND` to Python. Storing `UNBOUND`
resets the entry. The table is traced with the thread's roots.

**Exit hooks.** `pub type ExitHook = fn(&mut VmThread)`; `vm.at_exit(&mut self, hook:
ExitHook)` registers one, `vm.run_exit_hooks(&mut self)` runs and removes them: reverse
registration order, each at most once, a hook registered while they run runs next; an
exception a hook leaves pending is discarded (hooks report their own errors, e.g. through
`traceback::write_unraisable_message`). `program::run_file` runs them on every exit path
(§14). Users: the `atexit` module (its callbacks), the I/O layer (final flush; register it
first so it runs last), generator finalisation.

**Teardown hooks and the thread's lifecycle.** `pub type TeardownHook = fn(&mut VmThread)`;
`vm.at_teardown(&mut self, hook: TeardownHook)` registers native-only cleanup. Dropping a
`VmThread` runs, in order: the exit hooks that have not run yet (an embedder or test that never
called `run_file`), skipped while a panic unwinds because they may run Python; then the
teardown hooks, reverse registration order, each once, **always**, panicking included; then
the collector's root source is removed and the heap and stack mapping are freed. Teardown hooks
must not run Python or raise; they undo process-global registrations that point into the
thread (the `_signal` module's C-handler bridge to the poll word belongs there, not in an exit
hook).

## 3. Frames and the recursion depth

```text
BASE-4  caller_base   CallerBase: the caller's BASE
BASE-3  ret           FrameRet: PC + kind (PY, ENTRY, GEN, CONT)
BASE-2  func          the exact function being run (every frame has one)
BASE-1  info          FrameInfo: ret_dst | flags | nargs
BASE+0… slots         code.framesize() slots
```

**Reserved slots** (`Code::param_base`, equal to the compiler's `CodeUnit::param_base()` =
resumable + not `OPTIMIZED`): resumable code keeps its generator object in slot 0; code without
`OPTIMIZED` (module and class bodies, `exec`/`eval` code) keeps its locals mapping in the next
slot, `Code::locals_slot() -> Option<usize>` = `param_base - 1` (slot 0, or slot 1 in a
top-level-await module, which is a coroutine: slot 0 the coroutine, slot 1 the mapping).
Parameters start at `param_base`. Every reader of the locals mapping (`LOAD_NAME` and
friends, `LOAD_LOCALS`, `locals()`, frame objects, the binder, `run_with_locals`) uses
`locals_slot()`; nothing assumes slot 0.

| Kind | Pushed by | `ret` PC | Left by |
|---|---|---|---|
| `PY` | `frame::enter_py` (call handlers) | after the call's X word in the caller | `RETURN` → caller, same driver |
| `ENTRY` | `frame::push_entry` (Rust) | the pusher's published `th.pc` (frame walking only) | `RETURN` → `Ctl::Exit(value)`; unwinder → `Ctl::Exit(ERR)` |
| `GEN`, resumed from Rust | `generator::resume_native` | the resumer's published `th.pc`; `info.flags` has `frame::INFO_NATIVE_RESUMER` | yield/return → `Ctl::Exit(value)` |
| `GEN`, resumed by `SEND` | `generator::resume_from_send` | after `SEND`'s X word | yield → after `SEND`; return → `SEND`'s jump target |
| `GEN`, resumed by `SEND` for an `async_generator_asend` | `generator::resume_from_asend`; `info.flags` has `INFO_ASEND_RESUMER` (ADR 0091) | after `SEND`'s X word | delegated yield → after `SEND`; plain yield → `SEND`'s jump target (step completed); return → `StopAsyncIteration` at the `SEND` |
| `CONT` | `frame::enter_cont_init` (class calls), `frame::enter_py_above(.., Discard)`, `frame::enter_cont` (module `dunder`); §3.1 | after the instruction (its X word included) | `RETURN` → the continuation its `info.flags` id names, same driver; unwinder → caller like `PY` (`CONT_NEXT`, `CONT_MAP`, `CONT_FILTER` absorb `StopIteration`) |

**Frame tops (F1).** `frame::frame_top(base) = base + max(framesize, info.nargs)` (the sentinel
bottom frame, which has no function, has top = base). Rust frames are pushed at
`frame_top(th.base) + 4`. `ENTER` raises the high-water mark.

**Precise registers: live tops.** The compiler records, per code word, `live_top(pc)`: how many
leading slots of the frame may hold a live value while the instruction containing that word
executes (codegen.md, "Live tops": operands, destination, the whole call window with its four
header slots, handler targets, everything a resume/throw/close reads at a `YIELD`, and always
`nlocals <= live_top <= framesize`). `Code::live_top(pc: u32) -> usize` reads it (one byte per
word when `framesize <= 255`, else two; `framesize` when a hand-built unit has no table);
`Code::live_top_at(pc: *const Ins) -> Option<usize>` is `None` when the pointer is outside the
code; `Code::known_live_top(pc) -> Option<usize>` is the inline, call-free lookup for handlers,
`None` while a table that is computed on demand does not exist yet. `frame::report_stack(th,
roots)` is the collector's stack scan, walking the frames from the published innermost one:
- each frame: its four header words; then `[base, base + live_top(pc))`, with `pc` the
  published `th.pc` for the innermost frame and, for every other frame, the instruction it is
  suspended in (`ret - 1`, the call's X word, for `PY` and `SEND`-resumed `GEN` frames; the
  published PC its Rust pusher left for `ENTRY` and natively resumed `GEN` frames), capped at the
  next frame's header (a zero-copy callee owns its window);
- eligible ordinary JS frames refine the fixed prefix using the compiler's per-PC local
  collector set (codegen.md §1.3). Collection skips dead JS bindings and replaces stale
  stack references with `UNBOUND`; no extra bytecode is emitted at their last use and
  traces omit dead entries rather than emitting clearing stores on fast exits. A binding
  may therefore be absent from `frame.f_locals` even while its lexical scope is active.
  `--js-keep-dead-locals` restores scope lifetimes and exact
  Python introspection for JS locals. Python frames and captured cells are unaffected;
- a frame whose PC is the start of a call-family instruction (`CALL`, `CALL_KW`, `CALL_METHOD`,
  `CALL_EX` and their quickened forms; the innermost frame, or the caller of an `ENTRY`/natively
  resumed frame) does not report the window's two callee-written header words
  `[B-4, B-2)`: they are cleared instead. While a native callee runs they still hold whatever
  those registers last held (a dead temporary), never a live value; the callee, self and
  arguments (`B-2` up) are reported;
- everything else, between a frame's live end and the next frame's header and above the
  innermost frame's live end up to the high-water mark, is overwritten with `None`, and the
  high-water mark drops to the innermost live end.

Invariant: **every value-stack slot holds a value written since the last collection, a value
that collection reported, or a non-heap sentinel (`None`/`UNBOUND`)**. Hence a register that becomes live without having been
written (spare call-window header words, a destination not yet written, locals `ENTER` has not
cleared) is always safe to scan; a dead register keeps nothing alive. A too-small live top
therefore shows up as a wrong value (`None`) under `--gc-stress`, not as a dangling pointer.

**Fallback.** A frame whose PC is not inside its own code is scanned up to
`max(framesize, nargs)`: the innermost frame between `push_entry`/a generator resume and the
first `slow!` of its own code (argument binding, `ENTER`'s recursion check), and any frame
whose pusher published no PC (the module body's caller is the sentinel, so in practice only
Rust-pushed frames before their first instruction). There is no run-time cost: nothing is
cleared or recorded on the hot path; `ENTER` keeps its existing high-water compare.

**Generator images.** A collection reports a suspended image as it reports a frame at the
suspension pc (the collector set of the `YIELD`, or of a JIT exit's pc), minus the `YIELD`'s
send register and its item register unless the resume instruction's collector set holds it;
the dead slots become `None`. So `yield fs.pop()` keeps nothing alive once the consumer drops
the item, as in CPython, and `YIELD` itself does no liveness work. `YIELD` copies only the YIELD's live slots into the image and writes
`None` to the rest, so a suspended image keeps exactly the live registers (the image is traced
whole: created images hold the bound parameters and `UNBOUND`; a running generator's image is
its last suspension, traced conservatively until the next suspension or completion).

**Recursion depth.** `th.depth` counts the language frames on the stack in every driver (the
module body is depth 1); `th.recursion_limit` is `sys.getrecursionlimit()` (default 1000). The
**frame push** counts and checks: `enter_py`, `push_entry`, every generator resume (first one
included). When a push would exceed the limit, the exception is raised at the call without
installing the frame. The **callee's language** decides its type, including on a mixed stack:
Python raises `RecursionError: maximum recursion depth exceeded` and JavaScript raises
`RangeError: Maximum call stack size exceeded.` **Every pop decrements**:
`RETURN`/`RETURN_NONE` (all kinds), the unwinder, `YIELD`, generator completion, `pop_entry`.
`ENTER` checks available stack space (`BASE + framesize + 4 <= stack_end`) as a backstop
and uses the entering frame's language. Baseline slow steps and trace exits leave the
overflow to these same checks. Native nesting is limited by a separate native-stack guard:
`vm.check_native_nesting()` uses the language of the incoming frame, and recursive JS
native operations (e.g. array traversal, proxy forwarding, and callbacks nested in
`JSON.stringify`) use the same native budget and JS `RangeError`. The JSON writer keeps
its data traversal on a side stack (Bun's 40,000-container cap) rather than spending
native stack on finite input. Python native operations keep their contextual
`RecursionError: Stack overflow (used N kB) …`. An uncaught JS stack overflow reports its
captured stack as Bun does and exits with status 1. `sys.setrecursionlimit(n)` must raise
`RecursionError: cannot set the recursion limit to n at the recursion depth d: the limit
is too low` when `th.depth >= n`, and
`ValueError: recursion limit must be greater or equal than 1` for `n < 1` (oracle).

| Item | Meaning |
|---|---|
| `const unsafe fn frame::header(base: *mut Value, slot: isize) -> Value` | A header word (`abi::*_SLOT`). |
| `const unsafe fn frame::kbase_of(base) -> *const Value` | `KBASE` of the frame (its function's). |
| `unsafe fn frame::frame_top(base) -> *mut Value` | As above. |
| `fn frame::note_top(th: &mut Thread, top: *mut Value)` | Raise the high-water mark. |
| `unsafe fn frame::report_stack(th: *mut Thread, roots: &mut gc::Roots<'_>)` | The collector's stack scan (precise registers, above); called from the root source only. |
| `unsafe fn frame::enter_py(st: &mut St, o: impl Operands, ret_dst: usize, window: usize, nargs: usize, func: Value) -> Ctl` | Push a `PY` frame at caller slot `window` (callee already in `R[window-2]`, arguments bound), counting depth; `Ctl::Next` at the callee's `ENTER`, or `Ctl::Raise` past the limit. Fetch the X word first. |
| `unsafe fn frame::enter_py_above(st, o, function: Gc<Function>, args: &[Value], then: AfterCall) -> Ctl`, `enum AfterCall { Write(usize), Discard }`, `CONT_DISCARD` | Protocol calls without nested drivers: from an instruction with no call window (property getter/setter; `GET_ITEM`/`GET_ITEM_K` with a plain Python `__getitem__`, `SET_ITEM`/`SET_ITEM_K` with `__setitem__`, through `ops::access::python_dunder` and `slots::python_slot`). `frame::enter_cont` + `CONT_OPERATOR` (module `dunder`; every kind in §3.1): the arithmetic families (plain and in place) and the value-producing rich comparisons, when the operator protocol's first step (`number::operand_call` / `compare::compare_call`) is a plain Python method of fast arity 2 and an operand's class is a heap type, push that method as a `CONT` frame whose flags encode operation and stage (bits 0–3 id, 4–6 stage, 7 compare, 8 in place, 9–13 operator) and which keeps both operands in its two saved words below its header (`frame::cont_saved_slots`) (reported by `report_stack`); its return resumes the protocol natively (`operand_resume` / `compare_resume`) with the caller innermost at the instruction, so later steps and the `TypeError` behave as in CPython, pushes `function`'s frame above the running frame's top with `args` (exactly its fast arity) and continues at its `ENTER`. `Write(r)`: a `PY` frame whose result goes to `R[r]`; `Discard`: a `CONT` frame (`CONT_DISCARD`) whose result is dropped. Tracebacks and the unwinder see the caller at the instruction (`ret - 1`). |
| `const fn frame::push_depth(th: &mut Thread) -> bool`, `const fn frame::pop_depth(th: &mut Thread)` | The counter (false = would exceed; unchanged). |
| `unsafe fn frame::return_from(st: &mut St, o: impl Operands, value: Value) -> Ctl` | F4 for every frame kind (non-`PY` frames in the generic variant, D8, except a `CONT_JS_NEW` frame without a frame object). |
| `fn frame::push_entry(vm, function: Gc<Function>, args: &[Value]) -> PyResult<*mut Value>` | `ENTRY` frame with `args` in its first slots; publishes it as `th.base`. |
| `unsafe fn frame::pop_entry(vm, base)` | Drop an `ENTRY` frame that will not run. |
| `vm.python_frames(&self) -> frame::PythonFrames<'_>` | Safe walk of the live Python frames from the innermost (published `th.base`/`th.pc`) outwards, yielding `frame::PythonFrame { base: *mut Value, function: Gc<Function>, pc: *const Ins }` with `offset() -> u32` (word offset; `function.code().location(offset)` is the source position). Shared by `sys._getframe(depth)` (`traceback::live_frame(vm, f.base, f.pc)`), warnings stack levels, `inspect`. Native code reached through `slow!` sees its Python caller first; empty when no Python code runs. |
| `const unsafe fn frame::caller_of(base: *mut Value) -> Option<(*mut Value, *const Ins)>` | The caller of a live frame and the instruction it is executing (the call), `None` at the bottom; the step `python_frames` takes. Safety: `base` is a live frame. |
| `enum frame::Start { At(*const Ins), RaiseAt(*const Ins) }`, `unsafe fn frame::run_nested(vm, start: Start, base) -> u64` | Run a pushed `ENTRY`/`GEN` frame in a nested driver; `RaiseAt` unwinds the pending exception first. Restores the caller's published `pc`/`base`. |

### 3.1 Continuation frames for special methods (F5)

An instruction whose next protocol step is a plain Python special method (`dunder::python_method`:
`slots::python_slot` + an exact function whose fast arity is the method's; never a generator
function) pushes it as a frame of the running driver above the frame's top (no nested driver,
no native recursion). All entries are `unsafe fn dunder::start_*(st, o, …) -> Option<Ctl>`,
called in the generic variant (D8) after every X word is fetched; `None` = take the native path
unchanged. When the frame returns, `frame::return_cont` pops it, publishes the caller innermost
at the instruction (`th.pc = ret - 1`) and runs the kind's post-step (`dunder::resume`):

| Entry | Instruction(s) | Frame | Post-step / result |
|---|---|---|---|
| `start(.., Operator, a, b, dst)` | arithmetic, in-place, value rich comparisons | `CONT_OPERATOR` (3), saves `a, b` | `operand_resume` / `compare_resume` → `R[dst]` |
| `start_truth(.., value, TruthUse)` | `BR_TRUE`, `BR_FALSE` (`Branch(sense)`), `BOOL`, `NOT` (`Write { dst, negate }`) | `CONT_TRUTH` (4): `__bool__`, else `__len__` (Kind `Obj` only) | `bool_result` / `length_result(..)? != 0`; write or branch |
| `start_compare_branch(.., x, y, CmpFlags)` | `BR_CMP_VV`/`VK` | rich: `CONT_COMPARE_BRANCH` (6), saves `x, y`; `in`/`not in`: `CONT_CONTAINS` (5) | `compare_resume_bool` / `contains_result`; branch by C and X |
| `start_contains(.., item, container, negate, dst)` | `CMP_IN`, `CMP_NOT_IN` | `CONT_CONTAINS` (5) | `contains_result` → bool `R[dst]` |
| `start_unary(.., UnaryOp, value, dst)` | `NEG`, `POS`, `INVERT` | `PY` | the result |
| `start_iter(.., iterable, dst)` | `GET_ITER` | `CONT_ITER` (7) | `iter_result` → `R[dst]` |
| `start_next(.., iterator, dst)` | `ITER_NEXT` | `CONT_NEXT` (8) | item → `R[dst]`, back edge (X); `StopIteration` → loop exit (unwinder) |
| `iter_call(vm, iterator)` + `start_iter_call(.., call, item, dst)` | `ITER_NEXT_NATIVE` of an exact `map` over one iterator or an exact `filter`, whose function is an exact Python function of fast arity 1, over an exact list/tuple iterator or a range/dict/set iterator (stepped natively first; its end exits the loop) | `CONT_MAP` (13); `CONT_FILTER` (14), saves the item | map: result → `R[dst]`; filter: a true result (`number::truthy`) → the saved item to `R[dst]`, a false one runs the `ITER_NEXT` again; both take the back edge counting the loop's hot counter; `StopIteration` → loop exit (unwinder, and from the truth test) |
| `start_getattr(.., object, name, dst, method)` | `LOAD_ATTR`, `LOAD_METHOD` | pre-step `attribute::getattribute_opt` (slow path); on a miss `__getattr__` as `CONT_GETATTR` (11, `LOAD_ATTR`) or `CONT_METHOD_ATTR` (10, writes `NO_SELF` to `R[dst+2]`), both saving `object, name`; an `AttributeError` leaving the frame gets them as `name`/`obj` (`set_attribute_error_context`) | the value |
| `start_setattr(.., object, name, Option<value>)` | `STORE_ATTR`, `DELETE_ATTR` | `CONT_DISCARD` | dropped |
| `start_with_enter(.., manager, dst)` | `WITH_ENTER` | binds `__exit__` (slow path), `CONT_WITH_ENTER` (9), saves the exit | `R[dst] = exit`, `R[dst+1] = result` |
| `emit::start(.., ..)` (ADR 0200) | `CALL_METHOD`, and its `CALL_METHOD_NATIVE` plan marked `AUX_EMIT`, of the built-in `EventEmitter.prototype.emit` on a receiver whose `_events` is a plain null-prototype table, with a string event other than `'error'` and a plain JS function or exact array of listeners | `CONT_EMIT` (extended id `0x1f`); for an array, bit 8 set and the array and index in its two saved words, the array on `node:events`' emitting stack | the next listener of an array as another `CONT_EMIT` frame (or natively); a non-nullish result to `node:events`' `addCatch`; `true` → `R[dst]`; the unwinder pops the emitting stack |
| `start_with_exit(.., exit, exception, dst)` | `WITH_EXIT` of a bound exit `dunder::exit_params` accepts (positional arity 4, or at most four positional parameters and a `*args`, nothing else) | `PY`, args `(self, type, exc, tb)`, those past a packing exit's positional parameters as its `*args` tuple | the raw result |

- **State** lives in the frame: the id in `FrameInfo.flags` bits 0–3 (`frame::CONT_ID_MASK`); short id 15 (`frame::CONT_EXTENDED`) extends the id to bits 0–7 (`frame::cont_id`, `CONT_JS_NEW` = `0x0f`, `CONT_EMIT` = `0x1f`), whose data starts at bit 8; the
  kind's data above it (truth kinds: bits 12–13 use, 14 negate, 15 `WIDE`; `CONT_TRUTH` bit 4
  `__len__`; `CONT_NEXT` bit 15 `WIDE`; operator kinds: 4–6 stage, 7 compare, 8 in place, 9–13 operator), the destination
  in `ret_dst`, and up to `frame::MAX_SAVED_SLOTS` values just below the header
  (`frame::cont_saved_slots(flags)`), which `report_stack` reports with the frame. Branch
  displacements and `CmpFlags` are re-read from the instruction ending at `ret - 1` (the `WIDE`
  bit locates a prefix). Nothing else survives an instruction boundary, so every continuation
  is re-enterable (`--step-reenter`).
- **Errors.** An exception inside the method unwinds through the frame like a `PY` frame
  (traceback: the caller's line, then the method's). Returning or unwinding, the frame publishes its caller at
  `dunder::caller_pc`: `ret - 1`, or the instruction's start when its last word is a jump
  displacement (`BR_CMP_*`, `ITER_NEXT`), which the collector must never decode as an
  instruction. A post-step error is raised at the
  instruction with the method's frame gone (as in CPython). A continuation's backward branch
  polls (D5) like `poll_after!`.
- **Frames and depth.** `sys._getframe`/`python_frames()` see the method's frame, then the caller
  at the instruction; the frame counts against the recursion limit like any Python frame.
- **Generators.** A method frame never runs resumable code (fast arity excludes generators), and
  its caller cannot `YIELD` while the frame is above it, so no generator suspends below one.
- **Still nested** (`vm::call` → `ENTRY` frame): `__hash__`/`__eq__` reached from native dict,
  set and list code; builtins calling special methods (`len()`, `abs()`, `hash()`, `iter()`,
  `next()`, `sorted(key=)`…: the cached builtin call has no cheap way to recognise them);
  `GET_LEN`; `async with`; `__getattribute__` overrides; methods that are not plain fixed-arity
  functions; the steps after a protocol's first Python step (a reflected method after
  `NotImplemented`, the truth of a non-bool comparison or `__contains__` result).

## 4. Writing a handler

### 4.1 The body

```rust
#[inline(always)]
pub unsafe fn NAME(st: &mut St, o: impl Operands) -> Ctl
```

One body per opcode, named after it (`#![expect(non_snake_case, …)]` at the top of the file).
The drivers call it with `o: Narrow` (8-bit A/B/C, 16-bit D) and, inside `WIDE`, with
`o: WideOps` (16-bit A/B/C, 32-bit D) — the same source, monomorphised twice (§6).

**Safety contract of every body.** `st` is a driver's state at an instruction boundary of
verified code: `st.pc` is just past the core word, `st.base` is a live frame whose header and
`framesize` slots exist, `st.kbase` is its code's `K[0]`, `st.th` is the running thread, `o`
decodes the current instruction.

| To | Write |
|---|---|
| read an operand | `o.a()`, `o.b()`, `o.c()`, `o.d()`, `o.sd()` (signed D). **Never** `st.a()` etc.: they ignore `WIDE`. |
| know where the instruction starts | `o.start()` (the `WIDE` prefix if any): what `slow!` publishes. |
| read the X word | `st.fetch()` (`.bits()`, `.x_displacement()`); fetch before any jump or frame push. |
| read/write a register | `st.r(i)`, `st.w(i, v)` (no barrier: stack slots). |
| read a constant | `st.k(i)` |
| reach the code / caches | `code::running_code(st) -> Gc<Code>`, `code::attr_site(st, i) -> *mut AttrCache`, `global_site`, `call_site`, `item_site`, `iter_site` (§11.1). |
| jump | unconditional: `st.jump(d)` then `poll!(st, o)` if `d < 0`; conditional: `branch!(st, o, d)` on the taken side. |
| call anything that may allocate, raise or run Python | `slow!(st, o, helper(st.th, …))` (§5). |
| raise | through a slow path that raises and returns `ERR` (`slow!` then returns `Ctl::Raise`). |
| return / call | `frame::return_from`, `call::call_from_frame` & co. (§8). |

### 4.2 Rules

| Rule | Meaning in a body |
|---|---|
| **D1** | Bodies are driver-agnostic; never assume which driver runs them. |
| **D2** | `slow!` is the only way to call into anything that can allocate, raise or run Python. It publishes `th.pc = o.start()` and `th.base = st.base` first. |
| **D3** | Slow paths are `#[cold] #[inline(never)] pub unsafe extern "C" fn(th: *mut Thread, …) -> u64` (§5). |
| **D4** | A conditional change of `pc` uses `branch!` (barrier on the taken side). |
| **D5** | Every taken backward jump polls (`branch!` does; `JMP` calls `poll!`). |
| **D6** | No per-instruction mode checks; modes are tables (§7). |
| **D7** | Nothing survives in Rust locals across instructions: keep state in frame slots or the heap. |
| **D8** | Fast and generic variants. Every body is instantiated twice: the **fast variant** (`operand::Fast`, `O::FAST`) runs first in both drivers; there `slow!`, `slow_opt!`, `poll!` and `generic!` return `Ctl::Exit(slow::BAIL)` instead of calling out, and the driver re-runs the instruction from its first word in the **generic variant** (`Narrow`), out of line. So **no visible effect (register, heap, cache, warm-up counter or thread write) may precede the first `slow!`/`generic!` on any path**; local `st` changes (an X fetch, a jump) are fine. Put `generic!(st, o)` before anything a fast handler must not contain: a quickening miss (`quicken::miss`), an out-of-line call taking `St` by reference, a frame kind other than `PY` leaving (`return_from`), a `WIDE` instruction, a reraise. `poll_after!` (and `branch!`) at the end of an instruction instead publish the instruction and return `slow::POLL_AFTER`: the driver services the poll and continues. Result: the threaded fast handlers are leaves (no call, no stack frame, none of the pinned registers saved) and the `match` loop's `St` never has its address taken. |
| **H1** | Read every input before writing any output (`ADDVV r3, r3, r4`). |
| **H2** | Write outputs only on success (`slow!` returns `Ctl::Raise` before the write). |
| **H3** | Operands are verified: never bounds-check registers, constants, sites, jumps. |
| **H4** | Registers read as Python values never hold `UNBOUND`/`NO_SELF`/`MISSING`/`ERR` except where the opcode says so. |
| **H5** | Quickened forms behave exactly like their canonical opcode when guards fail. |
| **H6** | `WIDE` + core is one instruction; `o` hides the difference. |

After a slow call, re-read any register you still need (Python code may have rebound a local
through a frame object or a `LOAD_NAME` mapping); `st.base`/`st.kbase` stay valid.

### 4.3 The foundation's bodies, annotated

```rust
pub unsafe fn LOAD_CONST(st: &mut St, o: impl Operands) -> Ctl {
    unsafe { st.w(o.a(), st.k(o.d())) };   // H3: A and D verified; no barrier for stack slots
    Ctl::Next                               // D7: nothing kept
}

pub unsafe fn LOAD_SMALLINT(st: &mut St, o: impl Operands) -> Ctl {
    // 16-bit (32 with WIDE, H6) immediate: always an immediate int (V3)
    let value = Value::int(o.sd() as i64).expect("fits");
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

pub unsafe fn JMP(st: &mut St, o: impl Operands) -> Ctl {
    let displacement = o.sd();
    unsafe { st.jump(displacement) };        // unconditional: no barrier needed (D4)
    if displacement < 0 { poll!(st, o); }   // D5; poll! may return Ctl::Raise (async exception)
    Ctl::Next
}

pub unsafe fn ENTER(st: &mut St, o: impl Operands) -> Ctl {
    let code = unsafe { running_code(st) };                  // kbase[-6]
    let top = st.base.wrapping_add(code.framesize());
    if top.wrapping_add(FRAME_HEADER_SLOTS) > unsafe { (*st.th).stack_end } {
        let _ = slow!(st, o, recursion_error(st.th));         // D2: the only way to raise
        return Ctl::Raise;
    }
    note_top(unsafe { &mut *st.th }, top);                    // F1 high-water mark
    for slot in code.clear_start()..code.nlocals() { unsafe { st.w(slot, Value::UNBOUND) } }
    Ctl::Next
}

pub unsafe fn RETURN(st: &mut St, o: impl Operands) -> Ctl {
    let value = unsafe { st.r(o.a()) };
    unsafe { return_from(st, value) }   // F4: PY → caller (Next); ENTRY → Exit; GEN → finish
}

// The arithmetic family: one generic body (ops/arith.rs).
pub unsafe fn arith<F: Form>(st: &mut St, o: impl Operands, op: BinOp) -> Ctl {
    let (x, y) = unsafe { F::operands(st, o) };           // H1: both read first
    let result = match fast(op, x, y) {                   // INT×INT (V4 overflow → None), FLOAT×FLOAT; no switch after inlining
        Some(value) => value,
        None if F::INPLACE => slow!(st, o, inplace(st.th, x, y, op as u32)),
        None => slow!(st, o, binary(st.th, x, y, op as u32)),  // D2/D3; Raise on ERR (H2)
    };
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}
pub unsafe fn ADDVV(st: &mut St, o: impl Operands) -> Ctl { unsafe { arith::<Vv>(st, o, BinOp::Add) } }

// Truth branches (ops/control.rs).
unsafe fn branch_on_truth(st: &mut St, o: impl Operands, sense: BranchSense) -> Ctl {
    let value = unsafe { st.r(o.a()) };
    let holds = match quick_truth(value) {                 // decided by the tag alone (below)
        Some(holds) => holds,
        None => slow!(st, o, truth(st.th, value)) == Value::TRUE,   // number::truthy
    };
    if holds == (sense == BranchSense::IfTrue) {
        branch!(st, o, o.sd());                             // D4 barrier + jump + D5 poll if backwards
    }
    Ctl::Next
}
```

The foundation also provides `NOP`, `MOVE`, `CLEAR`, `LOAD_NONE`, `LOAD_BOOL`, `RETURN_NONE`,
`WIDE`, `BR_TRUE`, `BR_FALSE`.

**Truth testing.** Every handler that needs the truth of a value (`BR_TRUE`/`BR_FALSE`,
`NOT`, `BOOL`, the generic paths of compare-and-branch, …) first calls
`ops::control::quick_truth(value: Value) -> Option<bool>` (`pub(super)`, so visible to every
module under `src/ops/`): `bool`, `None`, immediate ints, floats (`NaN` is true) and exact big
ints (always true: V3 keeps zero out of `BIGINT`) are decided by the tag; `None` means
"call `slow!(st, o, control::truth(st.th, value))`", which runs `number::truthy`
(`__bool__`, `__len__`) and returns `TRUE`/`FALSE`. No handler writes its own inline truth
test.

### 4.4 How the groups' bodies read

```rust
/// LOAD_ATTR A, B, C: R[A] = getattr(R[B], attr[C])            (group C)
pub unsafe fn LOAD_ATTR(st: &mut St, o: impl Operands) -> Ctl {
    let (object, name) = unsafe { (st.r(o.b()), (*attr_site(st, o.c())).name) };
    let value = slow!(st, o, load_attr(st.th, object, name));      // attribute::getattr
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// BR_CMP_VK A, B, C + X: compare R[A] with K[B], jump by X when taken  (group A)
pub unsafe fn BR_CMP_VK(st: &mut St, o: impl Operands) -> Ctl {
    let (x, y) = unsafe { (st.r(o.a()), st.k(o.b())) };
    let jump = unsafe { st.fetch() }.x_displacement();            // X before any jump
    let flags = CmpFlags::from_u8(o.c() as u8).expect("verified");
    let taken = match ordering(x, y) {                             // INT×INT / FLOAT×FLOAT → CmpOrdering
        Some(outcome) if flags.op().is_ordering() => flags.taken(outcome),   // MASK path, no switch on the id
        _ => flags.branches_on(slow!(st, o, compare_truth(st.th, x, y, u32::from(flags.to_u8()))) == Value::TRUE),
    };
    if taken { branch!(st, o, jump); }
    Ctl::Next
}

/// CALL A, B, C + X:I_CALL                                         (group B)
pub unsafe fn CALL(st: &mut St, o: impl Operands) -> Ctl {
    let _site = unsafe { st.fetch() };
    unsafe { call_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE) }
}

/// BUILD_LIST A, B, C                                              (group A)
pub unsafe fn BUILD_LIST(st: &mut St, o: impl Operands) -> Ctl {
    let items = st.base.wrapping_add(o.b());                       // stack slots never move
    let list = slow!(st, o, build_list(st.th, items, o.c()));
    unsafe { st.w(o.a(), list) };
    Ctl::Next
}
#[cold] #[inline(never)]
pub unsafe extern "C" fn build_list(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    let (rt, items) = unsafe { (Rt::from_thread(th), slice::from_raw_parts(items, count)) };
    to_abi(list::from_slice(rt, items))
}
```

## 5. The slow-path guide

### 5.1 Signature and results

```rust
#[cold]
#[inline(never)]
pub unsafe extern "C" fn name(th: *mut Thread, /* Values, integers, raw frame pointers */) -> u64
```

- Arguments: `Value`s (`#[repr(transparent)]` over `u64`), integers, raw pointers into the
  running frame (`st.base.add(i)`; never into a heap buffer, G2).
- Result: a `Value`'s bits: the result; `Value::ERR` when it raised (exception pending on the
  runtime); `Value::MISSING` for a defined miss (no exception built); `Value::NONE` for "done".
- Conversions: `objects::to_abi(PyResult<Value>)`, `objects::lookup_to_abi(PyResult<Option<Value>>)`
  (`None` → `MISSING`), `objects::unit_to_abi(PyResult<()>)`, `vm::slow::truth_to_abi(PyResult<bool>)`
  (`TRUE`/`FALSE`/`ERR`).
- A slow path never touches `St`; control changes (calls, returns, jumps) are the body's.
- Shared slow paths: `slow::service_poll(th)`, `slow::recursion_error(th)` (always raises
  `RecursionError`, message `slow::RECURSION_MESSAGE`), `slow::invalid_opcode(th, byte: u32)`, `ops::control::truth(th, v)`,
  `ops::arith::{binary, inplace}(th, x, y, op: u32)`, `call::{call_slow, call_ex_slow}`.

### 5.2 Macros (crate-internal; `use crate::slow::{slow, slow_opt, poll, branch};`)

| Macro | Expands to |
|---|---|
| `slow!(st, o, call_expr)` | `publish(st, o)` (D2), `let bits: u64 = unsafe { call_expr }`; `ERR` → `return Ctl::Raise` from the body; else the `Value`. `st`, `o` are identifiers. |
| `slow_opt!(st, o, call_expr)` | As `slow!`, then `MISSING` → `None`, else `Some(value)`. |
| `poll!(st, o)` | A safepoint before the instruction's effects (`SEND`): `if th.pending_poll() != 0 { slow!(st, o, service_poll(st.th)) }` (bails in the fast variant). |
| `poll_after!(st, o)` | A safepoint at the end of an instruction: as `poll!` in the generic variant; in the fast variant it publishes the instruction and returns `slow::POLL_AFTER` (D8). |
| `branch!(st, o, displacement)` | `branch_barrier(); st.jump(d); if d < 0 { poll_after!(st, o) }` |
| `generic!(st, o)` | D8: leave the fast variant here (`slow::BAIL`); no-op in the generic variant. |

`slow::publish(st: &St, o: impl Operands)` is what `slow!` calls; only the unwinder's
`reraise` uses it directly.

### 5.3 Inside a slow path

Get the runtime (`unsafe { Rt::from_thread(th) }`) or the interpreter state
(`unsafe { VmThread::from_thread(th) }`), never both. Everything in objects-api §3–§8 applies:
CPython messages, misses as `None`, reentrancy (§7 there), G1–G4. A slow path may call Python
(`objects::call::call`, `call::call_value`), which runs nested drivers above the published
frame; it may not keep pointers into list or dict storage across such calls.

### 5.4 Polls

`poll!` services `th.poll` bits (`vm.service_poll()`), in this order: `POLL_CPU_PROFILE` and
`POLL_STACK_SAMPLE` → the requested sample of the published stack (`cpu_profile`,
`stack_sampler`; no heap allocation, no Python); `POLL_GC` → a full
collection; `POLL_WEAKREF` (raised by the weak sweep when callbacks were queued, possibly by
that collection) → `rt.service_weakref_callbacks()`, which runs the queued callbacks (Python;
errors reported by the runtime) and clears the bit (JIT trace code does not leave for it; a
collection that ends with it still pending for the `QUEUES_DUE_COLLECTIONS`th time, or a C-API
pending call from another thread, also raises `POLL_QUEUES_DUE`, which traces leave for and the
service clears: jit.md §10.5 "Determinism"); `POLL_COLLECTED` (raised by the root
source's `collection_finished`) → the collection hook with the recorded snapshot;
`POLL_SIGNAL` → the installed `SignalHook` on the main thread; `POLL_PENDING_CALL` →
main-only C pending calls and queues; `POLL_ASYNC_EXC` → raises the
exception given to `request_async_exception`, else `SystemExit(1)` when the thread's stop
request is set (`set_stop_request`); `POLL_GIL` (a thread waits for the GIL longer
than the switch interval, or `--thread-stress`) → hands the GIL over (deferred while the
recorder runs; §2.2). `poll!` runs inside `slow!`, so the frame is
published and rooted and no exception is pending; only a signal handler's error or the
asynchronous exception propagates.

## 6. WIDE

`WIDE` and `WIDE32` call `dispatch::run_wide`, a cold function that reads the prefix,
the `WIDE32` extension if present, and the core word, then runs the core opcode's body
with `WideOps` operands. Nested prefixes are invalid. Normal handlers keep `Narrow`
operands. Every body is its own generic implementation for wide operands;
families share one generic function (`arith::<Form>(st, o, op)`), so no body is written twice.
X words are never widened. `o.start()` is the prefix, the instruction's PC (codegen.md H6).

## 7. Routing and the drivers

**Routing.** `src/ops.rs` declares the handler modules and `pub use`s the body of every opcode
in the table; an opcode with no exported body is a compile error. A new handler file is added
with `mod <file>;` and its `pub use` line. Unassigned bytes raise
`SystemError: x2: invalid opcode byte 0x..`.

**Fast/generic split (D8).** The threaded handler of an opcode is its fast variant; a bail
tail-calls `generic::NAME` (same signature: today's body with slow paths inline and the
unwinder in place), a raise tail-calls `dispatch::raised`, a completed instruction with a poll
pending tail-calls `dispatch::poll_then_next`. An opcode whose fast variant has no path that
completes (`CALL_KW`, `BUILD_STR`, `ITER_NEXT_NATIVE`, `RAISE`, `RERAISE`, `LOAD_ATTR`,
`STORE_ATTR`, `LOAD_METHOD`) has `generic::NAME` itself in the threaded table. The `match`
loop keeps its `St` in a local that never has its address taken: it runs the fast variants
(`fast_body::NAME`, inlined in optimised builds, separate functions in debug builds so the
loop's frame does not hold every body's slots), and on a bail, raise or pending poll passes a
*spill copy* of the state to the out-of-line `run_generic`/`settle_spilled`/`poll_spilled`,
then reloads from it. A bail rebuilds
the instruction's start state from two words kept across the fast body (its start PC and frame
base; `KBASE` from the frame). `run_generic` and `run_wide` call one `#[inline(never)]` function
per opcode (`generic_body::NAME`, `wide_body::NAME`), so a bail, and any nested interpreter
entry under it, costs one body's frame, not the frames of all of them. The step-reenter
table and `WIDE` use the generic variant only.

**Drivers.** From `abi::for_each_op!`: the threaded table (handlers `become` the next one through
the thread's copy of the table), the step-reenter table (handlers publish `th.pc`/`th.base` and
leave with exit word `u64::MAX`; the driver rebuilds `KBASE` from the frame's function and
re-enters: `--step-reenter`), and the `loop { match }` driver (normal and step-reenter
instantiations). **Exit protocol:** `Ctl::Next` (continue at `st.pc`), `Ctl::Raise` (the
unwinder runs; it returns `Next` at a handler, `Exit(ERR)` out of the driver, or `Raise` to run
again when unwinding replaced the exception), `Ctl::Exit(word)` (leave the driver; the word is
a `Value`'s bits or `ERR`). Rust enters a driver only through `frame::run_nested`.

## 8. Calls (`call`)

| Item | Meaning |
|---|---|
| `unsafe fn call_from_frame(st, o, ret_dst: usize, window: usize, nargs: usize, kwnames: Value) -> Ctl` | `CALL`/`CALL_KW`: callee `R[window-2]`, values from `R[window]`, `kwnames` a tuple (call site) or `None`. Exact Python function at exact arity → inline `PY` frame; else `call_slow`. |
| `unsafe fn call_method_from_frame(st, o, ret_dst, b, count) -> Ctl` | `CALL_METHOD` (F6): `NO_SELF` → callee copied to `R[b-1]`, window `b+1`, `count` args; else window `b`, `count+1` args. |
| `unsafe fn call_ex_from_frame(st, o, ret_dst, window) -> Ctl` | `CALL_EX` with packs `R[window]` (tuple/list/iterable) and `R[window+1]` (`None` or exact dict of str keys). |
| `unsafe extern "C" fn call_slow(th, window: *mut Value, nargs, kwnames) -> u64` / `call_ex_slow(th, window) -> u64` | Python function or `method` bound to one: binds into the window, puts the function in `window[-2]`, returns `MISSING` (handler then calls `enter_py(.., nargs = 0, ..)`); resumable → the new generator; anything else → `objects::call::call` → result. |
| `fn call_value(vm, callable, args: &[Value], kwnames) -> PyResult<Value>` | Rust calling anything. |
| `fn call_python(vm, callable, args, kwnames) -> PyResult<Value>` | The call hook (exact functions): resumable → generator; else `ENTRY` frame, binding, nested driver. |
| `fn run_with_locals(vm, function: Gc<Function>, locals: Value) -> PyResult<Value>` | CPython's `_PyEval_Vector(func, locals, no arguments)`, for `__build_class__`, `exec` and `eval`: calls any exact function with zero arguments through the binder (`__build_class__(lambda x: None, 'C')` → `TypeError: <lambda>() missing 1 required positional argument: 'x'`); code without `OPTIMIZED` (module and class bodies) gets `locals` in slot 0; an optimized body ignores it; a resumable function returns its new generator unrun. Returns the body's result (`None`, or the `__class__` cell of a class body). Checks on the code object (`exec`'s free-variable rule) are the caller's. |
| `pub(crate) fn suggestion<'a, S: AsRef<str>>(name: &str, candidates: &'a [S]) -> Option<&'a str>` | CPython's `_Py_CalculateSuggestions` (`Did you mean 'x'?`): weighted Levenshtein, ≤ 40-byte names, < 750 candidates. Every package that suggests uses it. |
| `fn function_str(rt, callee) -> PyResult<String>` | `_PyObject_FunctionStr` for call-error messages (`DICT_MERGE`'s duplicate keyword). Since CPython 3.15 the star-argument errors name no callee: `Value after * must be an iterable, not T`, and `Value after ** must be a mapping, not T` only when the pack has no `keys` attribute (other `AttributeError`s from the merge propagate). |

**`**` packs.** `CALL_EX` rejects a keyword pack with a non-str key before calling, with
CPython's unprefixed `TypeError: keywords must be strings`, whatever the callee — except a class
whose `__new__` and `__init__` are both `object`'s, which reports `C() takes no arguments`
first, as in CPython. `DICT_MERGE` only reports duplicates.

**The binder** (F7) is CPython's `initialize_locals` with its messages: positional copy, `*args`
tuple, keywords matched by identity then string equality against the non-positional-only
parameters, `**kwargs` dict, then too-many-positional, positional defaults, keyword-only
defaults, missing arguments; "Did you mean" suggestions with CPython's Levenshtein metric. Names
the function by `__qualname__`. Tested against recorded oracle messages
(`crates/vm/tests/binder.rs`). Code without `OPTIMIZED` called like a function gets `None` in
its `locals_slot()` (`LOAD_NAME` must then raise CPython's `SystemError` for missing locals).

**Top-level await.** Module code compiled with `top_level_await` whose scope awaits is a
coroutine without `OPTIMIZED`. `run_with_locals` creates the coroutine without running
anything — image slot 0 the coroutine, slot 1 the locals mapping — and returns it; driving it
(`send(None)`, `await`) runs the module. Callers: `eval` returns the coroutine (awaiting it
produces the expression's value in eval mode, `None` in exec mode), `exec` drops it (CPython
3.14.6 then warns that it was never awaited). Probed:
`eval(compile("x = 1\ny = await A()", "<s>", "exec", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT), ns)`
returns a coroutine, `'x' not in ns` until the first `send(None)`.

**JavaScript construct frames and `new.target`** (`js_runtime::new_target`). `JsNew`
(`js_runtime::js_new`), `super(…)` into a function base (`construct_with_receiver`) and
`Reflect.construct` call the JS function they construct through `new_target::constructing`.
When the callee's code has `CodeFlags::JS_NEW_TARGET` (it reads `new.target`), that first
offers the target in the thread's two construct registers (per-thread state keys
`js.new_target.callee` and `js.new_target.target`: the function about to be entered and its
`new.target`) and clears both when the call returns, raised or not. The function's body
starts with `JsControl(NewTarget, receiver)`, before parameter defaults run code: it takes the
offer when the callee register is the function of the frame running it (`FUNC_SLOT`), and
otherwise answers the class of `receiver` (a class constructor's `this`: `new C()` allocates a
`C`, and `super(…)` into a JS class passes the derived instance), else `undefined`. So a plain
call, or another function the construct reaches before its callee, reads `undefined`.
Construct paths that enter a frame directly never offer: `JsNewPlan::arity` declines a
function plan (`CONT_JS_NEW` frames, `js_new_from_frame`) whose code has the flag, so such a
construct takes the generic `JsNew` call; class plans need no offer. The trace recorder
aborts at `JsControl(NewTarget, …)` (an inlined frame has no construct); the baseline tier runs
the call as a generic step with the frame published.
A `NATIVE_JS_NEW_CLASS` site constructs in either handler variant
(`ops::calls::js_new_class_quick`): the plan's class, metatype and initializer guards, the
initializer's `fast_arity` (linked, fixed positional, no `arguments`, not `JS_THIS`; missing
arguments become `undefined`, extra ones are dropped), room for its frame and depth, then the
receiver from the heap's charged grant (`instance::try_new_granted`: an `Instance`-family class
without trailing fields, `__del__` or abstract methods, never collecting) and the
`CONT_JS_NEW` frame. Any failed condition declines before an effect to `js_new_cached` in the
generic variant. The `RETURN` of a `CONT_JS_NEW` frame whose flags are exactly `CONT_JS_NEW`
(no frame object registered) pops it in either variant (`frame::return_js_new`): the returned
object, else the receiver kept below the header, goes to the caller's destination.

**JavaScript argument counts and rest parameters** (`call::argc_value`, `call::bind_js_rest`).
Code with `CodeFlags::JS_ARGC` (codegen.md, argument counts) gets the count of explicit
arguments, receiver excluded, as an int in its hidden parameter slot from every path that
binds a frame: `call::bind` and its fast paths, `bind_js_rest`, `bind_js_params`
(`JsEntry::argc`), `js_new_from_frame` and both tiers' entries. A JavaScript function whose
only non-positional parameter is a rest parameter (`VARARGS`, no `JS_ARGUMENTS`, `JS_ARGC`
allowed) binds through `bind_js_rest` without the generic argument binder: it roots its
inputs, then writes the formals (missing ones `undefined`), the rest array of the excess
arguments and the count into the new frame. A class constructor with a rest parameter takes
`JsNewPlan::arity`'s class plan through `prepare_init`, so `new` of it stays on the construct
fast path.

**JavaScript errors in the interpreter.** `new` of an exception class first asks
`js_runtime::new_plain_error` (`ops::calls::js_new_call`): an exact Error class given at most
a primitive message is built from the prepared key layout without a call (jit.md §11
"Constructing JavaScript errors"); anything else is declined with nothing done and takes the
construct paths above. Type versions, each naming one class in one state, key what the
interpreter remembers between two such operations, in `Interpreter` cells: whether a class
takes that path (`js_error_classes`), `Error.stackTraceLimit` as a plain number
(`js_stack_limit`, by the version of `Error`, which any store to the class changes), and the
exception types a `catch` clause receives as they are (`js_caught_types`, for `JsUnwrapExc`:
neither a wrapped thrown value nor an exception JS code must let through; the
`NATIVE_JS_UNWRAP` plan answers from it without the call), and the classes whose `args` is
`BaseException`'s (`js_plain_args`, for `super(message)` below). `value instanceof
class`, for an object that keeps no prototype of its own, is remembered by the two versions
(`js_instance_answers`) and read only under the class's `js_instance_targets` proof that no
`Symbol.hasInstance` method applies. Errors captured from the same frames share one frames
tuple (state key `js.Error.lastStack`): it is immutable and no JS property names it.
A JS class extending `Error` takes the class construct path (`JsNewPlan::Class`): its
receiver comes from the ordinary exception allocator (`typeops::allocate_instance`), and
`super(message)` reaching `Error`'s initializer on that fresh instance gives it the same
prepared own properties as `new Error(message)` (`init_fresh_error`): one copy of the prepared
key table with both values written in (`dict::copy_with_values`) and the `message` attribute
literal as its metadata. A store adding a plain
own property to such an error (`this.name = …`; `js_runtime::js_set_prop_slow` first, the
native-expando store too) skips the general `OrdinarySet` walk once a walk of the class's
prototype chain proved that `key` meets no accessor, read-only property, proxy or exotic
there: the proof (state key `js.Error.storeProofs`, at most eight) holds the key, the
class version (which pins every class prototype view on the chain) and each dict on the
chain with its keys version. Under that literal metadata (or none) every own key but a
described `message` is a writable data property, so the store skips the own-key probe for
those keys and overwrites one that exists, as `OrdinarySet` does.

**JavaScript `+` with a string.** When `+` has a string operand and the numeric fast path
declines, the handlers call `concat_slow` (`ops::js`), whose
`js_runtime::js_concat_primitive` joins an exact string with an exact string
(`string::concat_utf16`), an immediate int (`string::concat_i64`: the digits written into
the joined string, no intermediate string), a float (its shortest round-trip spelling
formatted on the stack), a boolean, `null` or `undefined` (`string::concat_ascii`) in one
allocation; any other operand (objects, symbols, BigInts) declines before anything runs to
`js_binop_slow`'s `ToPrimitive` path. The baseline tier calls the same function from its
`+` template's cold path with the instruction published, and the tracing JIT lowers
`str + int` and `str + float` to `js_concat_int`/`js_concat_float` (jit-ir.md).

**JavaScript string conversion and padding in the interpreter.** A template literal converts
each part that is not statically a string with `JS_UNARY` `TOSTRING` (an immediate int through
`string::from_i64`, which writes the digits into the one allocation) and joins two or more
parts with `BUILD_STR`, whose JS body is `format::build_js_str` (objects-api.md): three or
four nonempty inline Latin-1 parts take `string::join_narrow` (one allocation, one byte copy
per part), two to
eight nonempty Latin-1 parts are copied in one pass, any other shape takes the general join
with its surrogate pairing. `String(x)` at a `CALL_BUILTIN_TYPE` site calls
`js_runtime::string_conversion` (caches.md "Call forms"): the conversion alone, a symbol's
description included, under the site's callee and version guards; `new String(x)`,
`super(…)` of a subclass and every other way to reach the constructor keep the class call.
`padStart`/`padEnd` (`js_runtime::protos::pad`) return the receiver's string when the target length
does not exceed its UTF-16 length or the filler is empty, in that order, and otherwise raise
`RangeError: Invalid string length` above V8's `String::kMaxLength` (2^29 − 24 units)
before anything is built; a `null` or `undefined` receiver raises `TypeError` naming the
method. Unless the filler's used units hold a surrogate or the receiver stores a joinable
surrogate pair as two points, `string::padded` builds the result directly: the receiver's
units, one period of the filler and doubling copies of it (a fill of one unit is one `memset`
or vector fill), reading the receiver's ASCII flag instead of scanning its text; otherwise the
UTF-16 path joins the units. `Array.prototype.join` on an array of only holes, `undefined`
and `null`, with no own properties, no locked elements and (when it has holes) no indexed
property on `Array.prototype` or `Object.prototype`, repeats the separator `length − 1`
times. The length of a trace's JS template plan
(`format::plan_length`, jit-ir.md `STR_PLAN`) is the UTF-16 length of the string
`format::build_plan` makes from the same plan and operands, measured without laying the
pieces out.

## 9. The unwinder (`unwind`)

`unsafe fn unwind(st: &mut St) -> Ctl` (drivers call it) and `unsafe fn reraise(st: &mut St, o:
impl Operands, exception: Value) -> Ctl` (`RERAISE` returns it). Per frame, from the published
`th.pc`:

1. **Record** (skipped by `reraise` for its own frame): materialise the exception (lazy builtin
   exceptions become instances only here); if it is not `vm.last_annotated()`, set
   `__context__ = sys.exception()` with CPython's cycle breaking and remember it; prepend a
   traceback entry (§12). Errors while recording drop the entry, never the exception.
2. **Look up** `code.handler_at(pc)` (binary search). Hit: `R[exc_dst] = exception`, clear the
   pending state and `last_annotated`, continue at `target`.
3. **Pop** (`pop_depth`): `PY` and `CONT` → caller at faulting PC `ret - 1` (no continuation
   runs, except that a `StopIteration` leaving a `CONT_NEXT`, `CONT_MAP` or `CONT_FILTER` frame is cleared and the caller
   continues after its `ITER_NEXT`, the loop's exit); `ENTRY` → `Exit(ERR)`; `GEN`
   → finish the generator (PEP 479: `StopIteration`, or `StopAsyncIteration` in an async
   generator, becomes `RuntimeError: <noun> raised StopIteration` with cause and context set),
   then the resumer (Rust → `Exit(ERR)`, `SEND` → caller like `PY`).

`vm.raise_propagating(e)` marks `e` as already chained: use it to re-raise an instance without
touching `__context__` (`throw()`, `RERAISE`). A plain `rt.raise_value(e)` (the `RAISE`
handler) chains. Exceptions raised in Rust and caught in Rust without a Python frame in between
stay lazy.

## 10. Generators (`generator`)

Objects: §11.5. Lifecycle per codegen.md §1.6:

| Item | Meaning |
|---|---|
| `enum Sent { Yielded(Value), Returned(Value) }`, `enum Resume { Send(Value), Throw(Value) }` | |
| `fn send(vm, object: AnyGen, value) -> PyResult<Sent>` | `send`/`__next__`/one await step: running → `ValueError: <noun> already executing`; finished generator/async generator → `Returned(None)`, finished coroutine → `RuntimeError: cannot reuse already awaited coroutine`; fresh + non-`None` → `TypeError: can't send non-None value to a just-started <noun>`. |
| `fn throw_args(vm: &mut VmThread, object: AnyGen, args: &[Value]) -> PyResult<Sent>` | The only throw entry (`gen.throw`, `coro.throw`, `athrow`, `aclose`): CPython's `_gen_throw`. `args` are the caller's 1–3 **raw** arguments (arity checked by the caller). Suspended at a delegating `YIELD`: the raw arguments go unchanged to the delegate — an exact generator/coroutine recursively, anything else via its `throw` method, even invalid ones (`throw(1)` → `delegate.throw(1)`); a `GeneratorExit` class or instance closes the delegate instead (not on the async-generator path, CPython's `close_on_genexit = 0`), then is injected; a delegate's return value (or `StopIteration`) resumes at the loop's `done`; another exception from it is raised at the `YIELD`. Injection (no delegate, a delegate without `throw`, after closing) normalises with `coro::normalize_throw(vm, args)` first (its errors win), then checks the state: running → `ValueError: … already executing`; finished coroutine → `RuntimeError: cannot reuse already awaited coroutine`; finished → the exception propagates; fresh → raised at the first instruction (the object finishes); else raised at the `YIELD`. |
| `fn close(vm, object) -> PyResult<Value>` | 3.14 semantics: fresh → finished, `None`; suspended → `GeneratorExit` at the `YIELD` (delegate closed first); returns the generator's return value; yielding → `RuntimeError: <noun> ignored GeneratorExit`. |
| `fn finalize(vm, object)` | `_PyGen_Finalize`: for the collector's finalizer queue and shutdown. Async generator with a finalizer → called with the object; never-run coroutine → left alone (CPython's `RuntimeWarning: coroutine 'Q' was never awaited` is the branch marked `WARNINGS HOOK` in `generator::finalize`, where the warnings system hooks in; until then nothing is printed); else `close()`; errors unraisable. |
| `fn resume_native(vm, object, Resume) -> u64` | The primitive under the three above (exit word; read `object.state()`). |
| `fn consume(vm, object, sink: &mut dyn GeneratorSink) -> Option<PyResult<Consumed>>`, `INFO_FEED_RESUMER` | The runtime's generator consume hook (`objects::container::consume`; its users: `list::extend_iterator` for `list(g)`, `tuple(g)`, `sorted(g)`, `str.join(g)`, `list.extend(g)`, and the per-item consumers `sum`, `min`/`max`, `any`/`all`, set/dict construction): runs an exact generator in **one** nested driver. Its `GEN` frame has `INFO_NATIVE_RESUMER | INFO_FEED_RESUMER`; each `YIELD` (generic variant, D2 published) offers the item to the sink (`GeneratorSink::accept`, which never runs Python) and, on `SinkStep::Next`, continues at its resume point with `None` in the send slot, without suspending (no image copy, no frame pop/push, no driver exit). `Stop`/`Decline` suspend normally at that `YIELD` (`Consumed::Stopped` / `Declined(item)`); an error from the sink suspends there and propagates. Return → `Exhausted` (value dropped). `None` (caller iterates per item) for coroutines/async generators, a running generator, and while `vm.tracing_active()`. ADR 0023. |
| `unsafe fn resume_from_send(st, o, object, sent, ret_dst) -> Ctl` | `SEND` with an exact generator/coroutine delegate (fetch the X word first; check the state as `send` does). |
| `unsafe fn resume_from_asend(st, o, delegate, sent) -> Option<Ctl>`, `INFO_ASEND_RESUMER`, `unsafe fn asend_unwound(vm, object, base, info)` | `SEND` (generic variant, X word fetched) with an exact `async_generator_asend` delegate whose step is a plain resume (`coro::asend_step`): acquires the async generator and pushes its frame; `None` with nothing done otherwise. Leaving the frame applies `async_result` (ADR 0091); the unwinder calls `asend_unwound` after finishing the object. |
| `unsafe fn resume_from_iter(st, o, object, ret_dst) -> Ctl`, `INFO_ITER_RESUMER` | `ITER_NEXT_GEN`: resumes an exact generator in the current driver (no native `__next__`, no nested driver). Its `GEN` frame has `INFO_ITER_RESUMER`: a yield writes `R[ret_dst]` and continues at `ITER_NEXT`'s jump target (the loop body; the generator's own loop polls, so no poll is needed on this edge), a return continues after the instruction without a value and without `StopIteration`. Exceptions leave the frame as for `SEND` (PEP 479 included). Resumes copy only the image's live slots (`live_top(yield_pc)`), suspensions copy the YIELD's live slots back and lower `GenCore::image_top` to them (only `[0, image_top)` is initialised and traced; `set_slot` raises it, filling the gap; `[live, image_top)` is cleared to `None` only once a frame object exists, see §11.5), through `objects::copy_values`, or in the handlers' fast variants (at most `LEAF_SLOTS` = 16 slots) through `copy_words`, one constant-size chunk per bit of the count (16/8/4/2/1 values: a few 16-byte moves, no `memcpy` call, no per-word loop): resume and suspend are O(live slots). The suspension's live top comes from the K block's two yield entries (`KBlockHeader::yield_tops`, `code::cached_yield_top`): the fast `YIELD` reads it with one load and compare; a miss reads the code's table inline (`Code::known_live_top`, no call) and records it (`Code::record_yield_top`, newest first, so a body alternating between two `YIELD`s hits both); only code whose table is not computed yet takes the generic variant, which computes it (`Code::yield_live_top`). The fast `YIELD` delivers only to resumers whose delivery needs no call (`FAST_YIELD_RESUMERS`: native non-job, `SEND`, `ITER_NEXT_GEN`, call, asend, async-for); the rest take the generic variant, so the fast variant is a leaf. Running the frame resident in its heap image was rejected on the numbers: the benchmark generators have 4–8 slot frames, so the copies are two to four 16-byte moves each way, while a heap-resident frame would change F1/F4/F8 (frames off the value stack, the stack walker, unwinder, live-top root scan and `report_stack` following links into heap images, callee frames of a running generator on the main stack above a frame that is not) for every frame walk. |
| `unsafe fn suspend(st, o, value, send_slot: usize) -> Ctl` | The `YIELD` body's work (`send_slot` = B). |
| `unsafe fn finish(st, value) -> Ctl`, `fn finish_object(vm: &VmThread, object)` | Return / exception completion. |
| `unsafe fn running(base) -> AnyGen` | Slot 0 of a resumable frame. |
| `fn alloc(rt, kind: GenKind, function: Gc<Function>) -> PyResult<AnyGen>` | Creation (the call path does it; slot 0 and parameters bound into the image). |

A narrow delegated `YIELD` (C = `YIELD_DELEGATED`, no `WIDE` prefix) saves its SEND (`yield_pc - 2`) as
the resume PC, so a send/next re-enters the delegation loop at the SEND; a `WIDE` one resumes
at the next instruction (the compiler's `JMP` back to the SEND). The loop's safepoint (D5) is
`SEND`'s own `poll!` at its start. `RESUME A, D` only stores `None` in `R[A]` (the first send must be `None`; a throw into a fresh
object never reaches it).

`anext(iterator, default)` retains the original `__anext__()` awaitable. Each `next`,
`send`, `throw` or `close` resolves its await iterator anew and forwards the corresponding
operation; for an exact coroutine these are `coroutine_wrapper` operations, not a new
`GET_AWAITABLE` instruction. Only `StopAsyncIteration` from the forwarded operation
becomes `StopIteration(default)`. Closing a finished coroutine succeeds; resuming it
still raises the coroutine reuse error.

## 11. Runtime objects

### 11.1 `code` (`code::Code`, family `Code`, type `code`)

Fixed-size object (240 bytes, its own size class) owning two out-of-line blocks, each one
exact-size allocation (its tables are views into them, each kept as a `u32` byte offset into its
block and a `u32` length; the blocks and `words` are the direct pointers, and the K block starts
the block). The descriptors of the cache arrays and of `cells` are fields of the object; those
of the load block's other tables end the load block (`BlockTables`, `Code::block_tables`), so a
code object that was never prepared, as most of a program's are, carries none:

- **The block** (`build_block`, when the unit is prepared): the **K block** (`KBlockHeader` then the
  constants; `KBASE = K[0]`), `words` (execution copy;
  quickening rewrites opcode bytes), the position runs (eight bytes each, `pc: u16`, line
  relative to `co_firstlineno`, end-line delta and both columns in a byte, when every run of
  the code fits, which is 99.7% of the stdlib's code objects; the 20-byte `PositionEntry`
  otherwise; `Code::positions()` decodes, `location(pc)` binary-searches either form),
  `exceptions`, `cells`, `slot_names`,
  `loops`, the live tops, `hot` (the loop slots: `loop_counter(offset)`; the entry counter is
  `entry_counter()`, in the K block header; [jit.md](jit.md) §2, ADR 0026) and the **site
  descriptors**: `attr_name(i)`, `global_name(i)`, `call_kwnames(i)` (`None` for a call
  without keywords; stored as a `K` index or `NO_KWNAMES`), `iter_site_kind(i)`,
  `item_site_count()`, with `attr_site_count()` … `iter_site_count()`.
- **The cache arrays** (`attr_sites()` … `iter_sites()`), created cold on the code's first
  execution (`materialise`); empty before, with the K block header's cache pointers null.
  The same block ends with `canon` (the canonical words, immutable): `materialise` copies
  them from the execution copy, which equals them until the first run but for its entry
  byte; `canon()` on code that never ran allocates the block with only them (uncounted
  until `materialise` completes it). Code that never runs keeps one instruction copy
  (−0.43 MB after `import asyncio`, where about 700 of 3,790 code objects run); no reader
  is on a dispatch path.

**Deferred nested units.** A blob's root is prepared immediately; a child code constant
starts as a real `Code` with name, qualname, filename and frame shape, retaining the
indexed blob and its interpreter-private string table. `MAKE_FUNCTION` can copy the
docstring without loading the body. `code::prepare` builds only that unit's tables and
constants, leaving its own child units deferred. It publishes the load block only after
all its names and constants are ready. The body is prepared before first call (including
creating a generator) or table introspection; marshal prepares the descendant tree too.
A deferred function's entry pointers are null: ordinary calls link it before binding,
and special-method continuations check its signature and link it before pushing their
frame in the same driver. Every function made from a code object shares its immutable
execution address, even when those functions first link at different times.
GC traces the backing string table but does not expose it through Python GC inspection.
`Code::short_body::<N>()` (crate-private) gives the canonical words of a body of exactly
`N` instructions without preparing it, from the pending unit or blob of deferred code and
from `canon()` otherwise; `None` for another length or a JS function still held as source.
The JS callback classifier ([jit.md](jit.md) §11 "Callback-taking builtins") reads a
callback that has never run through it; nothing else may use it to avoid `prepare`.

**Shared strings.** Each blob string is built on demand and shared across its units. A
marked string is interned, including `co_name`; `co_qualname` equal to that name and
`co_filename` for sibling units share their respective string objects.

**JS source text stays in the blob.** A JS function's metadata record ends its pool
(`length`, source text, optional entry pairs, the record tuple). Preparing a blob unit
leaves the source text out of `K` (`undefined` there and in the record) and keeps a strong
reference to the blob in the prepared code instead (`code.replace()` copies share it);
`code::js_function_source` builds the str from the blob string when
`Function.prototype.toString` asks, identical to what preparing would have built, and
`to_unit` (marshal) restores the constant. `code::js_function_length` never builds it.
`co_consts` shows `undefined` for that entry. The blob is kept anyway while any unit of it
is deferred; most module blobs are (omp at its prompt: 0.8 of 88 MB of blobs had been
freed). Units loaded without a blob keep the source as an ordinary constant.

**Lazy execution state** (ADR 0037). Of the code objects a program loads, most never run
(measured on CPython 3.14.6 importing `site` and eight common modules: 2,049 code objects,
421 executed). When `prepare` or `replace` builds the block, it writes
`code::LAZY_ENTRY` (0xef, the top of the reserved `J*` range, never an `Op`) as the opcode
byte of word 0 of the execution copy. Every way into code starts at word 0: calls (all call
paths set `PC = function.entry()`, the execution copy's start, which never moves), `ENTRY`
frames (module, class and `exec`/`eval` bodies, `vm::call`), continuation frames, and the
first resume of a generator or coroutine (`entry + pc` with `pc = 0`); a `throw()` into a
created generator unwinds from word 0 without running an instruction; `code.replace()` copies
and code-cache loads go through `build_block`. So every dispatch table reaches the lazy byte
through its reserved-byte entry: `dispatch::reserved` (fast variant bails first, D8) calls
`code::materialise_entry` through `slow!` with `th.pc` = word 0, which allocates the cache
arrays in one block (all records cold: counter 0, or `DISABLED` under `--no-quicken`), points
the K block header at them, restores `ENTER` at word 0, and re-runs the instruction. Tracing
(`dispatch::trace_step`) materialises before calling `trace::before_instruction`, and the
recorder skips the lazy byte, so both see the code's `ENTER` as before. After the first
execution the entry is `ENTER` again: the hot path pays nothing. A failed allocation raises
`MemoryError` at word 0 of the callee's frame (no handler covers it; the frame is popped) and
leaves the code as it was, callable. Readers of sites before execution use the descriptors
(`co_names`, `code.replace` validation, `_x2`) and `site_state(kind, i)`, which reports a
cold state for code that has not run; `is_materialised()` tells which. The GC traces cache
records only once they exist. `vm.fail_next_materialisation()` makes the next one fail
(the `MemoryError` path's test hook).

```rust
#[repr(C)] pub struct KBlockHeader {     // kbase[-14] .. kbase[-1]
    pub entry: *const Ins,                                        // kbase[-14]: the entry word
    pub fast_arity: u16, pub receiver_arity: u16, reserved: u32,  // kbase[-13]
    pub yield_tops: [u64; 2],             // pc << 32 | live_top(pc) of the last two YIELDs (NO_YIELD_TOP: empty)
    js_bin: *mut JsBinSite, pub baseline: *const u8,              // kbase[-10], kbase[-9]
    pub hot_mask: u32, pub hot_entry: u16, pub hot_armed_mib: u16,  // jit.md §2, §10.1
    pub hot: *mut u16,                                            // hot-counter loop slots
    pub code: Value, pub attr: *mut AttrCache, pub global: *mut GlobalCache,
    pub call: *mut CallCache, pub item: *mut ItemCache, pub iter: *mut IterCache }
```

The five record types (`AttrCache`, `GlobalCache`, `CallCache`, `ItemCache`, `IterCache`, each
with a `SiteState`), their guards and the quickening protocol are specified in
[caches.md](caches.md): `name`/`kwnames`/`site` are immutable, the rest belongs to quickening (a
store into a `cached` field must be followed by `rt.barrier(code)`; `cached` is traced).

Accessors on `Code`: `argcount() posonly() kwonly() nlocals() framesize() param_base()
param_count() clear_start()` (usize), `locals_slot() -> Option<usize>` (§3, reserved slots), `first_line() flags() -> u32`, `has_flags(CodeFlags) ->
bool`, `is_resumable()`, `set_iterable_coroutine()` (`CO_ITERABLE_COROUTINE = 0x100`), `name()
qualname() filename() names() -> Value`, `name_at(NameIdx) -> Value`, `canon() -> &[Ins]`,
`words() -> *mut Ins`, `at(pc: u32) -> *const Ins`, `pc_of(*const Ins) -> u32`, `kbase()`,
`consts() -> &[Value]`, `docstring() -> Value`, `docstring_index() -> u32` (`NO_DOCSTRING`),
`attr_sites() global_sites() call_sites() item_sites() iter_sites()` (slices),
`slot_names() -> &[NameIdx]`, `slot_name(slot) -> Value`, `cells() -> &[CellDesc]`,
`exceptions()`, `handler_at(pc) -> Option<ExceptionEntry>`, `positions()`, `location(pc) ->
Location` (`Location::NONE` when none), `loops()`, `hot() -> *mut u16`, `loop_counter(offset: u32) -> *mut u16`, `entry_counter() -> *mut u16`.
Free functions: `unsafe kblock_header(kbase) -> &KBlockHeader`, `unsafe running_code(&St) ->
Gc<Code>`, `unsafe attr_site/global_site/call_site/item_site/iter_site(&St, usize) -> *mut …`,
`load(vm, &CodeUnit) -> PyResult<Gc<Code>>`, `prepare(vm, Gc<Code>) -> PyResult<()>`
(load block only), `materialise(vm, Gc<Code>) -> PyResult<()>` (cache arrays),
`unsafe extern "C" materialise_entry(th) -> u64`, `function_spec(Value) -> FunctionSpec`,
`class_pattern(Value) -> (usize, Value)`, `fix_filename(rt: &mut Rt, code: Gc<Code>, filename:
Value) -> PyResult<()>` (`_imp._fix_co_filename`: nothing when the filename already equals
`filename`; else the code and, recursively, every code constant whose filename equals the
code's original one get `filename`, others and their children untouched; non-str →
`TypeError: _fix_co_filename() argument 2 must be str, not T`).

**Constants** (codegen.md §1.4): as listed there, plus: `Str` interned when all bytes are ASCII
letters, digits or `_`; `FrozenSet` built by calling `frozenset` on the items tuple;
`Function(spec)` is the runtime-private immediate int `inputs | base << 4 | cells << 24`
(decode with `code::function_spec`); `ClassPattern` is the tuple `(positional, keyword-name
tuple)` (`code::class_pattern`); `co_consts` exposes its keyword tuple. `KwNames` and
`Template` are tuples; `Intrinsic` is private and is supplied by the thread's table.

Python attributes (group B installs them): `co_name co_qualname co_filename co_firstlineno
co_flags co_argcount co_posonlyargcount co_kwonlyargcount co_nlocals co_varnames
co_cellvars co_freevars co_names co_consts co_stacksize co_code co_linetable co_lines()
co_positions() replace() __repr__` with the derivations in the `code` module docs.

**Bytecode attributes.** CPython bytecode is unavailable for ordinary x2 code objects (ADR 0011): `co_code` and
`_co_code_adaptive` are x2's opaque bytecode (CPython `NOP` units carrying `x2w\x05`, a build
magic, canonical words and position-based execution tables, including the virtual tuple
descriptors of [ADR 0229](../adr/0229-virtual-tuple-locals.md) and the membership regions of
[ADR 0230](../adr/0230-dis-presents-lowered-membership.md)). `co_linetable` encodes the same
locations as `co_positions()` in CPython's location format, one code unit per x2 word, not per
opaque `NOP`. `co_exceptiontable` is `b""` and `co_lnotab` is gone. `replace()` accepts opaque
bytecode and the code object's own location table. `types.CodeType(...)` decodes the payload
with bounds and field checks, derives loop targets and live tops, verifies the unit and
installs the supplied Python constants and metadata. It needs neither the source code nor a
registry entry; the sender and receiver must have the same build magic. Stand-ins report the
table bytes they were given. A CPython twin (ADR 0181) reports emitted CPython fields but still
runs the original x2 body. When a twin recently handed out its `co_code`, matching its
fields in `types.CodeType(...)` copies it, allowing a different filename. `twin.replace()`
does not need the registry to make that copy. `marshal` carries the fields and body across
processes (ADR 0079).
Remote inspection reports the frame's names but no location or
opcode if its location table exceeds 64 KiB. One code word is one two-byte code unit: `co_lines()` ranges,
`f_lasti`, `tb_lasti` and monitoring offsets are `2 * pc`. `_varname_from_oparg(i)` is entry `i` of CPython's
fast-locals-plus order (`callables::locals_plus`: `co_varnames`, the non-parameter cells, `co_freevars`); stand-ins raise
`NotImplementedError('CPython bytecode is not available for x2 code objects')`. The stdlib `dis` presents x2 code in
CPython's instruction vocabulary (ADR 0094, `_x2`'s `dis_view`); `callables::{visible_consts,
name_indices}` give it the `co_consts`/`co_names` positions, and `code::opaque_code` reads
just the canonical words and membership regions (ADR 0230) from the wire prefix.

`replace(vm, code: Gc<Code>, changes: &CodeReplace) -> PyResult<Gc<Code>>` builds a runnable copy
(`code.replace`, `code.__replace__`, ADR 0036): canonical words copied, a fresh execution copy,
cold sites and hot counters, the original's tables, the K block copied then patched; `CodeReplace`
carries `name`, `qualname`, `filename`, `first_line`, `flags`, `consts` (`(tuple, K indices)`),
`names` (a names tuple indexed like the original's, possibly longer; sites follow it by position),
`slot_names`, `cells`. `callables` does the argument checks. A name-only replacement can still be
twinned: use the original verified twin and apply the corresponding substitutions to its
CPython name table by spelling (ADR 0181).

### 11.2 `function` (`function::Function`, tag `Kind::Func`, one `__dict__` field)

Hot fields `code()` and `kbase()`; through the K block header before `KBASE` (`kbase[-14]` the entry word, `kbase[-13]` the two arities) `entry()`; `version()`, `fast_arity()` (`NO_FAST_ARITY`), and
`receiver_arity()`, the count a call whose receiver leads the window accepts (unlike
`fast_arity()`, set for `JavaScript` code whose slot 0 is `this`: `CodeFlags::JS_THIS`);
`positional_arity()` (unlinked, a native's or Python caller's positional count: a class
method's or accessor's (`METHOD | JS_THIS`) includes the receiver);
`globals() builtins() defaults() kwdefaults() closure()`, `field(FunctionField)` (an unset
`__type_params__` reads `UNBOUND`; `function::field_value(rt, f, field)` gives `()`). Mutation:
`function::set_field(vm, f, FunctionField, v) -> PyResult<()>` (new version for `Defaults`,
`KwDefaults`, `Closure`), `function::init_field(rt, f, field, v)` for the globals, builtins
or closure of a fresh function (never allocates), `function::init_input(rt, f, field, v) ->
PyResult<()>` for any member, `function::set_code(vm, f, code)`. A function has one of two
layouts, fixed when it is made (`function::is_compact(code)`: `CodeFlags::JS`). Both start
with the header (its `aux` word is the version), the code, globals, builtins, closure and
`KBASE`, then the `__dict__` field: a compact function is those 64 bytes. A full function
goes on with the out-of-line table, `__defaults__`, `__kwdefaults__`, `__module__` and the
shown code: 104 bytes, a 112-byte slot. The slot's size class tells the layouts apart. A
function made before its code is prepared is unlinked until its first call: its `KBASE` is
`code::unlinked_kbase()`, whose header has `NO_FAST_ARITY` arities and a null entry word. A compact function reads those
as their defaults (`None`; `__module__` as `globals['__name__']` when read, `UNBOUND` from
`field`, resolved by `field_value`) until one is stored: the first store allocates one private
table for all of them, held in a weak identity map in the `function` type's native data, so
it can fail. Machine code loads no tail member.
`Name QualName Doc Annotate Annotations TypeParams` (`FunctionField::is_extra`) live in
a private six-entry table allocated by the first store that differs from the default (the
shown code's name and qualname, `None`, `None`, `UNBOUND`, `()`; for JS code a name equal in
text to the default counts as the default). `set_code` stores the old names first. Creation: `function::new(vm, code, globals,
builtins) -> PyResult<Gc<Function>>` (name/qualname/doc from the code, `__module__` from
`globals['__name__']`, `__type_params__ = ()`, `__annotations__` UNBOUND = not computed).
`unsafe frame_function(func: Value) -> &Function` reads a frame's function unchecked.
`FunctionField { Globals Builtins Defaults KwDefaults Closure Name QualName Doc Module Annotate
Annotations TypeParams }`. Python attributes (group B): the table in the `function` module
docs (`__code__` checks the free-variable count, `__defaults__` tuple or `None`, …, `__dict__`
via `objects::typeops::SUBTYPE_DICT`, `__get__` → `descr::new_bound_method`, `__repr__`
`<function Q at 0x…>`).

**Globals** are a dict or a dict subclass (`types.FunctionType(code, DictSubclass(...))`
works; `__module__` is read from the dict's storage). CPython 3.14.6 semantics for a dict
subclass as globals, which group C implements: `LOAD_GLOBAL` (and the globals step of
`LOAD_NAME`/`LOAD_FROM_DICT_OR_GLOBALS`) uses the mapping protocol when globals or builtins is
not an exact dict, so an overridden `__getitem__` runs and `__missing__` answers (a value
found that way is final; builtins are not consulted); `STORE_GLOBAL`/`DELETE_GLOBAL` use the
dict storage directly (`__setitem__`/`__delitem__` overrides do not run); `LOAD_NAME`,
`STORE_NAME`, `DELETE_NAME` on a module body whose locals mapping is that subclass use its
`__getitem__`/`__setitem__`/`__delitem__`. Exact dicts take the direct dict paths.

### 11.3 `cell` (`cell::ClosureCell`, family `Cell`)

`get() -> Value` (`UNBOUND` empty), `is_empty()`, `cell::set(rt, cell, v)`, `cell::new(rt,
contents) -> PyResult<Gc<ClosureCell>>`. Python (group B): `cell_contents` (get/set/delete;
`ValueError: Cell is empty`), `cell(…)`, comparisons, `__repr__`.

`cell::set_external(rt, cell, v)` is the store for everything outside the bytecode
(`cell_contents`, the C API, a frame's locals proxy): it also reports the cell to the JIT,
whose traces may hold an initialized JavaScript `const` cell's contents as a constant.

### 11.4 `module` (`module::Module`, family `Module`, `__dict__` = field 0)

`module::new(rt, name) -> PyResult<Gc<Module>>` (namespace with `__name__`, `__doc__`,
`__package__`, `__loader__`, `__spec__`), `module::alloc(rt, ty)`, `module::namespace(m) ->
Gc<Dict>`. Attribute access is the generic one (finds the namespace field). Python (group C):
read-only `__dict__`, `__init__(name, doc=None)`, PEP 562 `__getattr__` fallback with
`AttributeError: module 'm' has no attribute 'x'`, `__dir__`, `__repr__`.

### 11.5 Generators (`generator::{Generator, Coroutine, AsyncGenerator}`, `AnyGen`)

`GenCore` + inline slot image of `framesize` values, of which only `[0, image_top)` is initialised and traced: `alloc` is one uninitialised allocation with the core zeroed and no image write (the binder's `set_slot` calls write the prefix), a suspension lowers the top to the `YIELD`'s live top, retirement drops it to 0 without writing. Slots above the top are never read except by a frame object's `f_locals`: `set_frame` fills them once (`UNBOUND` before the first run, `None` after) and suspensions keep them `None` while a frame object exists. Accessors: `state() -> GenState
{Created, Suspended, Running, Finished}`, `flags()/set_flags()` (`ASYNC_RUNNING`,
`ASYNC_HOOKS_INITED`, `AWAITED` belong to E; `JS_BODY`, set at allocation, marks a JavaScript
body for the resume's sent value), `pc() yield_pc() send_slot() nslots()`, `func()`,
`name() qualname()`, `finalizer()`, `exc()`. `AnyGen::downcast(v)`, `kind() -> GenKind`,
`value()`, `slots()`, `set_slot(rt, i, v)`, `set_name`, `set_qualname`, `set_finalizer`,
`frame()`/`set_frame(rt, v)` (the cached frame object; use `traceback::generator_frame`),
`set_state`, `delegate() -> Option<Value>`. `GenKind::{of(&Code), builtin(), noun()}`.
Python attributes (group E): the table in the `generator` module docs.

## 12. Tracebacks and frame objects (`traceback`)

A traceback is a chain of `traceback` objects (fields: next, function, pc), the entry recorded
last first. Derived on access: `tb_next` (settable, loop-checked), `tb_lineno` (position table;
`None` for line 0), `tb_lasti = 2 * pc`, `tb_frame` (the frame object of the frame the entry was
recorded in, ADR 0075; made on first access for an entry recorded without its frame). `frame` objects:
`f_code f_globals f_builtins f_locals f_lineno` (settable through `trace::set_f_lineno`) `f_lasti f_back f_trace f_trace_lines f_trace_opcodes clear() __repr__` (`traceback::{frame_trace, frame_trace_lines, frame_trace_opcodes}` read the trace fields; stores call `trace::note_frame_trace`). A
frame reached through a traceback keeps the locals it had when the exception left it (a frame that
caught the exception: its locals when it returned), and its `f_back` is its caller's frame object.
The copy from an eligible JS frame uses the same local mask as a collection at its last
instruction; the frame object or traceback cannot resurrect last-use-dead bindings.

`traceback::init` registers the ready traceback type with `vm.rt.set_traceback_type(traceback)`
as well as the VM type registry's `TRACEBACK_TYPE` key. The objects runtime roots that type
and validates both `e.with_traceback(value)` and `e.__traceback__ = value`: only `None` or
instances of the registered traceback type are accepted; otherwise they raise
`TypeError: __traceback__ must be a traceback or None`. `with_traceback` returns `e`.
`del e.__traceback__` raises `TypeError: __traceback__ may not be deleted`, without changing
the field. Before interpreter registration the objects-only runtime accepts only `None`.

| Item | Meaning |
|---|---|
| `fn new_entry(vm, next: Value, function: Value, pc: u32) -> PyResult<Value>` | An entry recorded without its frame (a lazy import's declaration site). |
| `unsafe fn new_entry_at(vm, next, function, pc: u32, base, caught: bool, callee: Option<Fields>) -> PyResult<(Value, Fields)>` | What the unwinder records for the live frame at `base`, with the entry's fields. It holds the frame's frame object when the frame has one, when a handler of that frame catches (`caught`; the frame notes `pc` as where its exception was raised), or for a generator's frame; otherwise it names the frame by address and `tb_frame` is made when read (ADR 0075). `callee` (the entry of the frame popped just before), or a `next` waiting for this frame, is linked back to the new entry. |
| `struct SlotCopies`, `unsafe fn keep_entry_locals(vm, fields: Fields, base, copies: &mut SlotCopies) -> Option<Fields>` | Before the unwinder pops the frame at `base`: an entry that still names the frame copies its fixed slots into the unwinding's shared `SlotCopies` (module and class bodies keep their namespace) and records the caller's address; returns the fields that wait for the caller's entry. Never fails. |
| `unsafe fn note_reraise(vm, base, code, pc: u32)` | The unwinder took a re-raised exception to a handler of the frame at `base`: unless the instruction restores the frame's position (a `with` exit path's or cleanup handler's `RERAISE`, as CPython's `RERAISE` with an oparg), the frame notes `pc` as where its exception was raised. |
| `unsafe fn generator_finished(vm, object, base, pc: *const Ins)` | A generator's frame is left by `RETURN` or by an exception: its frame object, if any, takes a copy of the final fixed slots and its final position and is detached from the generator (`f_generator` `None`; the generator keeps no frame). |
| `fn generator_frame(vm: &mut VmThread, object: AnyGen) -> PyResult<Value>` | `gi_frame`/`cr_frame`/`ag_frame`: the same frame object on every call while the generator is created, suspended or running (made on first access, cached in the generator), `None` once finished. Its attributes read the generator's live state: `f_locals` a fresh snapshot of the image (of the stack frame while running); `f_lineno`/`f_lasti` the first instruction before the first resume, the suspended `YIELD`, the executing instruction while running, the line it ended on once finished (recorded by `generator_finished` when the frame object existed by then, else the last `YIELD`); `f_back` the resumer's frame while running, else `None`; `clear()` closes a fresh generator, raises `RuntimeError: cannot clear a suspended frame` / `cannot clear an executing frame`, drops a finished one's locals. A generator whose frame object exists keeps its last locals when it finishes. `live_frame` returns this object for a running generator's frame. |
| `static TRACEBACK_TYPE`, `static FRAME_TYPE: TypeKey` | The two types (§2.1). |
| `unsafe fn live_frame(vm, base, pc: *const Ins) -> PyResult<Value>` | `sys._getframe`, `f_back`: the frame object of one live frame (callers' objects are made only when `f_back` is read); one object per running frame (a registry ordered by `BASE`). Function frames' `f_locals` is a write-through `FrameLocalsProxy` (`FRAME_LOCALS_PROXY_TYPE`, PEP 667, ADR 0044). |
| `unsafe fn release_frame_object(vm, base, pc: Option<*const Ins>)`, `unsafe extern "C" fn release_on_return(th, value) -> u64`, `fn has_cont_frame_objects(vm) -> bool` | Called when a frame is popped (`RETURN` for `PY`/`ENTRY` frames flagged `frame::INFO_FRAME_OBJECT` or `CONT` frames while the count is nonzero, the unwinder, `pop_entry`): its frame object takes a copy of the fixed slots, its final position (`pc`; a `with` exit or cleanup-handler `RERAISE` goes back to where the exception was raised in the frame, as CPython's) and its caller's frame object as `f_back`. Any new frame-pop path must call it. |
| `unsafe fn frame_locals(vm, base) -> PyResult<Value>` | `locals()`: the namespace of module/class bodies, else a snapshot dict (cells dereferenced). |
| `fn exception_field(rt, e, Name) -> PyResult<Value>`, `fn set_exception_field(rt, e, Name, v) -> PyResult<()>` | `__traceback__ __cause__ __context__ __suppress_context__` through `BaseException`'s own descriptors. |
| `fn format_exception(vm, e) -> String` | CPython's uncaught-exception text (chains, `Traceback (most recent call last):`, `File "…", line N, in name` + source line, repetition cut-off, `SyntaxError` location, qualified type line, notes). |
| `fn write_unraisable(vm, context: Value)` | `PyErr_WriteUnraisable(context)`: as below with no message; default output `Exception ignored in: <repr(context)>` + the exception. |
| `fn write_unraisable_message(vm: &mut VmThread, context: Value, message: &str)` | `PyErr_FormatUnraisable(message)` (`context` = the hook's `object`, `None` for plain `FormatUnraisable`): takes the pending exception (nothing pending → nothing happens) and calls `sys.unraisablehook` (looked up on `vm.sys_module()`) with a `sys.UnraisableHookArgs` (`exc_type exc_value exc_traceback err_msg object`, type key `UNRAISABLE_HOOK_ARGS_TYPE`); a missing/`None` hook or `sys.__unraisablehook__` itself → `write_default_unraisable`; a hook that raises → default output `Exception ignored in sys.unraisablehook: <repr(hook)>` + the hook's error. Nothing is pending afterwards. |
| `fn report_unraisable_exception(vm: &mut VmThread, exception: Value, context: Value, message: &str)` | The same for an exception already taken (not pending); empty `message` = none. The runtime's unraisable hook uses it. |
| `fn write_default_unraisable(vm, exception: Value, message: Value, context: Value)` | CPython 3.15's default hook output on stderr: with `context`, `<message>: <repr(context)>` (or `Exception ignored in: <repr>`), else `<message>:`, then the exception as the default `sys.excepthook` renders it (`format_exception`: carets, chained exceptions, notes, group trees, suggestions; `traceback._print_exception_bltin(exc_value, file)`). While the interpreter finalizes, CPython's C writer instead: the traceback without carets or chained exceptions, then `module.qualname: str(value)` (the colon even for an empty message), no notes, no group tree. G's `sys.__unraisablehook__(args)` calls it with the argument's fields (`exc_value`, `err_msg`, `object`; `exc_type`/`exc_traceback` are not used, as in 3.15). |

### 12.1 Tracing and monitoring (`trace`, `monitoring`)

`sys.settrace`, `sys.setprofile` and `sys.monitoring` (PEP 669) share one event layer
(`trace`); `settrace`/`setprofile` are its tools 7 and 6, as in CPython (ADR 0012, ADR 0027).

| Item | Contract |
|---|---|
| `VmThread.trace: TraceState` | Per-thread state in the stable block, no `Value` inside (G1); `active()` is true while a legacy adapter of this thread or any tool of the interpreter has events. Per-thread values (trace and profile functions, frame objects, a pending call's callable) live in the per-thread rooted list `trace.roots`; the interpreter's (tool names, callbacks, `DISABLE`/`MISSING`, kept code objects) in `trace.tools`. |
| `Interpreter.monitoring: MonitoringSets` | The interpreter's `sys.monitoring` global and local event sets and `DISABLE`d locations (not swapped); every change bumps a generation that `trace::after_switch_in` (at block activation) compares. |
| `VmThread::set_tracing(on)` (state.rs) | D6: on = every driver of the thread steps one instruction at a time from the next boundary; off restores the configured table. Only `trace::refresh` calls it. |
| `unsafe fn before_instruction(th, pc, base) -> Step` | Called by `dispatch::execute` before each instruction while active, with `th.pc`/`th.base` published. `Step::Run(p)`: run the instruction at `p` (an `f_lineno` jump target or `pc`); `Step::Raise`: a callback raised, the exception is pending at `pc`; the driver unwinds. |
| `fn on_raise(vm, base, pc, reraise)`, `fn on_handled(vm, base, pc) -> bool`, `fn on_unwind(vm, base, pc)` | Unwinder hooks (`RAISE`/`RERAISE`, `C_RAISE`, `PY_THROW`; `EXCEPTION_HANDLED`; `PY_UNWIND`). Each keeps the pending exception pending unless a callback raised, which replaces it; `on_handled` returns false then. |
| `unsafe fn cached_frame(vm, base, function)`, `fn remember_frame(vm, base, frame)`, `fn note_frame_trace(vm, frame)` | One frame object per live frame while tracing (or once `f_trace` was assigned): `traceback::live_frame` returns and refreshes the cached object. |
| `fn set_f_lineno(rt, frame, value)` | The `f_lineno` setter (jump rules below). |
| `VmThread::tracing_active()` | Paths that skip frames or instructions (generator drains) take the stepping path while true. |

Events derive from the shadow stack of frames the layer has seen: an unknown base is a new
activation (`PY_START` at word 0, else `PY_RESUME`); `RETURN`/`RETURN_NONE`/`YIELD` give
`PY_RETURN`/`PY_YIELD`; `LINE` fires when the position-table line differs from the previous
instruction's in the frame (`ENTER`/`RESUME` have none), the legacy `'line'` also on a
backward jump to the same line; `JUMP`/`BRANCH_LEFT`/`BRANCH_RIGHT`/`STOP_ITERATION` come from
the previous instruction and where control went; `CALL` from the call operands, then
`C_RETURN` at the frame's next instruction (`C_RAISE` in the unwinder) when the callee is
neither a Python function nor a bound method. Callbacks run with delivery off. Offsets passed
to callbacks are `2 * word offset` (the `f_lasti` unit).

`f_lineno` assignment: only from a trace function during a `line`/jump/resume/yield event of
that frame (CPython's messages otherwise). The target is the first instruction of the first
line at or after the requested one; it is refused with `ValueError` when it needs more live
temporaries than the current position (`can't jump into the body of a for loop`) or lies in
a different exception-table region (`can't jump into an 'except' block as there's no
exception`, or x2's `can't jump out of a 'try' or 'with' block`). Unbound locals become
`None` with CPython 3.14's `RuntimeWarning`.

## 13. Rooting rules for vm code

- **Roots** are: the live slots of every frame on the value stack (§3, "Precise registers":
  `live_top(pc)` per frame, the rest of the stack is cleared at each collection); everything
  `Rt::report_roots` covers (pending exception, extra root ranges, builtin types, names,
  singletons); the thread's bottom handled-exception value, builtins, modules, intrinsics,
  common constants, the canonical `sys` module, async exception, `last_annotated`, the
  async-generator hooks, the type
  registry (§2.1); and the
  native stack and registers (conservative). Code objects (constants, caches) are reached
  through the functions in frames; generator images through generator objects.
- **When a collection can happen**: inside any allocation and at `poll!` — i.e. only inside a
  `slow!` call or Rust code reached from one. Handler code between slow calls never collects.
- `slow!` publishes `th.base` first, so the running frame's slots are roots during the call.
  Values in Rust locals are roots (conservative scan). Values in a `Vec` are **not**: use
  `abi::rooted(cx, len, |cx, slots| …)` (`cx` is `&mut Rt` or `&mut VmThread`) for writable
  temporaries, or register an already-filled immutable slice with `abi::RootRange` (G1).
  Set scratch values through `RootSlots`; read views are zero-copy and exclude writers
  without excluding the collector.
- **The driver floor (explicit `gc.collect()`).** `frame::run_nested` captures the callee-saved
  registers (`gc::NativeFloor`) when it enters a driver and publishes the snapshot's address
  as `vm.driver_native_sp()`; an explicit `gc.collect()` scans the native stack only from
  there upward (`Heap::collect_with_native_floor`), so stale spills in the frames below cannot
  keep garbage alive. Invariant that makes it sound: **between a driver's entry and a native
  function called through a slow path, no native frame holds a heap value that is not also
  in the value stack (the frame's registers, the call window), a code constant, or a
  registered root (`RootRange`, `abi::rooted`, `Rt::report_roots` fields)**. The frames
  this covers: `dispatch::execute` and the handlers (state pointers only), every `slow!` slow
  path and the call paths (`call::call_slow`/`call_ex_slow`, `objects::call::call`,
  `descr::call_native`), and the native function itself up to its `gc.collect()`. Values
  those frames create and pass on must be rooted before the native runs (a `CALL_EX`
  keyword-name tuple, a class call's fresh instance (kept in `R[B-3]`), an argument array
  built from a bound method and its receiver). Implicit collections (allocation, polls)
  still scan the whole native stack.
  The word after the snapshot holds the enclosing activation's floor (`frame::DriverFloors`
  walks the chain, innermost first): one floor per activation, as many as frames Rust pushed
  (`PythonFrame::entered`), which is how a crash report places each activation's Python
  frames among the native ones.
  `BytesIO.write` also uses the floor for the full collection of its export check, but only
  before acquiring the source and only with direct-call provenance. `call_slow`, `call_ex`
  and the cached native call helpers certify the immediate published call window, including
  baseline calls. The `NativeFn::OneArgWithFrameOrigin` body receives that argument; calls
  through an arbitrary native helper do not inherit it. `CALLG` also publishes a window, but a
  running trace may still need references held only in native spill slots, so this check uses
  the whole native stack whenever a trace is on the current mutator's stack.
- **Stale conservative roots of the `match` driver.** `run_match`'s own frame is small (224
  bytes in the release build: `sub sp, sp, #0xe0`), but its inlined fast bodies keep operand
  `Value`s in callee-saved registers (`x21`–`x23` load frame slots at 14 sites of
  `run_match::<false, PLAIN>`), and those registers keep their last value until reused. Any
  out-of-line step (a generic body, a slow path, a nested driver) saves them in a callee's
  frame or the collector's register spill, so an implicit collection can see a few stale
  objects (and everything they reach) as roots, per nested `match` driver. The threaded
  driver keeps only interpreter state in its pinned registers. This is the likely reason
  raytrace keeps more reachable under `--driver=match` (12.67 MB vs 7.87 MB after the last
  collection); correctness is unaffected, and the default (threaded) driver is the one `cargo x gate 8`
  measures.
- Never leave a value you still need in a register at or above the current instruction's
  live top across anything that can collect: the collector clears it. Handlers only touch
  their own operands, which the compiler counts as live.
- A frame you push must have all four header words written before you publish its `BASE`;
  values you copy above the published frame's top are not roots until that frame is published
  (do not allocate in between).
- Across a slow call you may hold: `Value`s and `Gc`s in locals, raw pointers to stack slots,
  pointers into an object's own inline storage (tuple items, fields, code tables). You may not
  hold: pointers into list items, dict entries or other resizable buffers (G2), references
  derived from `VmThread::from_thread` after the slow path returned.
- Stores into heap objects go through the barrier (G3): `ValueCell::set`, `Fields::set`,
  `AnyGen::set_slot`, `rt.barrier(owner)` after raw stores.
- `--gc-stress` collects at every allocation; every handler group is tested under it.

## 14. Running a program (`program`, `x2`)

`fn program::run_file(vm, path: &str) -> u8` returns the exit status. Runtime source handling
is shared in `vm::source`: `decode(vm, raw, filename, SourceKind) -> PyResult<String>`,
`compile(vm, raw, filename, &compiler::Options) -> PyResult<CodeUnit>` (byte/import semantics),
`compile_file(vm, raw, filename, &compiler::Options) -> PyResult<CodeUnit>` (direct CLI-file
semantics), and `compile_text(vm, text, filename, &compiler::Options) -> PyResult<CodeUnit>`
(already-decoded module text; no decoding and no compile audit). Decoder failures and
parser/compiler errors become Python exceptions with their source attributes populated;
`source::syntax_error(vm, error, text, filename) -> Raised` shares that conversion with
callers compiling other parse modes. Byte compilation audits `(raw_bytes, filename)` before
decoding except for raw NUL; file compilation audits `(None, filename)` before decoding.
The decoder uses the runtime codec registry and normalized text is passed to the parser
without decoding it again. Direct CLI files use the stateless codec bridge; differences in
user-defined incremental decoders, including a missing incremental decoder, are outside
this bridge. Source inspection (`get_source`) also uses byte-compilation decoding policy;
malformed/custom-codec inspection therefore shares its exception wrapping and generated-NUL
truncation.

**The script's name** (CPython 3.9+, probed on 3.14.6). `fn program::main_path(path: &str) ->
String` turns the command-line path into the name the script runs under: an absolute path
stays exactly as given (`/tmp/x.py` is not resolved to `/private/tmp/x.py`, `//` is kept); a
relative one is `getcwd()` (the physical directory: a shell in `/tmp/p` yields
`/private/tmp/p`), one `/`, then the path as given, with no `.`/`..`/`//` normalisation and no
symlink resolution (`./sub/../s.py` → `/private/tmp/p/./sub/../s.py`; at `/` the result
starts with `//`, as in CPython). `run_file` uses it for `__file__`, the code's filename
(tracebacks, syntax errors) and the `can't open file '…'` message; `source::compile_file` keeps the
filename it is given (`compile(src, 'relative.py', 'exec')`). For the builtins crate, in the
same run: `sys.argv[0]` is the path exactly as typed (`sub/s.py`), and `sys.path[0]` is
`realpath(dirname(main_path(path)))`, symlinks resolved (`link.py` → `sub/s.py` gives
`/private/tmp/p/sub`). Compile errors print CPython's block
(`File "…", line N`, source, caret, `SyntaxError: msg`) with status 1; `__main__` gets
`__name__ __doc__ __package__ __loader__ __spec__ __builtins__ __file__` (no `__cached__` since CPython 3.15) and an entry
in `sys.modules`; uncaught `SystemExit` → its code (`None` 0, int, else printed + 1); other
uncaught exceptions → `format_exception` on stderr, status 1; unreadable file → status 2.

**Uncaught exceptions** (CPython's `_PyErr_PrintEx`, probed on 3.14.6). `SystemExit` exits
with its code and touches nothing in `sys` (`sys.last_exc` stays unset). Any other exception:
`sys.last_exc`, `sys.last_type`, `sys.last_value`, `sys.last_traceback` are set on
`vm.sys_module()` (they do not exist before), then `sys.excepthook(type, value, traceback)` is
called: missing → `sys.excepthook is missing` + the traceback; identical to
`sys.__excepthook__` → the traceback is printed directly; the hook raises `SystemExit` → that
exit status; the hook raises anything else (a `None` hook's `TypeError: 'NoneType' object is
not callable` included) → `Error in sys.excepthook:`, its error, a blank line, `Original
exception was:`, the original; otherwise status 1. Without a `sys` module the traceback is
printed directly.

**`sys.is_finalizing()`** (`vm.is_finalizing()`) becomes true after the exit hooks have run:
CPython 3.14.6's `atexit` callbacks see `False`, objects finalised at shutdown see
`True`.

**Exit order** (CPython 3.14.6, probed): the module body ends → the standard streams are
flushed (`flush_io`: `run_file` flushes Rust's stdout and stderr) → an uncaught exception's
traceback (or `SystemExit` handling) → the exit hooks (`vm.run_exit_hooks()`: `atexit`
callbacks last-registered first, each failure reported as `Exception ignored in atexit
callback <repr>:` + traceback through `sys.unraisablehook`, then the I/O layer's final flush)
→ exit. Exit hooks never change the status: a callback raising `ValueError` or `SystemExit(5)`
leaves 0 after a normal end, 3 after `sys.exit(3)`, 1 after an uncaught exception. The hooks
also run after a compile error and when the file cannot be opened. Dropping the `VmThread` afterwards runs only its teardown hooks (§2.1); exit hooks never run twice.

### 14.1 The command line, flags and targets

`program::parse_command_line(args, env: &dyn Fn(&str) -> Option<String>) ->
Result<Command, CliError>` is CPython 3.15.2's parser (probed) for `-b -B -c -d -E -h -?
-I -m -O -P -q -R -s -S -u -V -W -x -X`, `--help`, `--version` and x2's long options
(`--driver=`, `--gc-stress`, `--gc-at=`, `--gc-verify`, `--gc-stats`, `--no-quicken`, `--deopt-stress`,
`--deopt-seed=`, `--cache-stats`, `--step-reenter`, `--no-hot`, `--hot-loop=`, `--hot-func=`,
`--record[=FILE]`, `--js-keep-dead-locals`). The last option trades JS collection precision
for full scope-lifetime frame introspection (see “Precise registers” above).
`Command::{Run(Box<Invocation>), Version(level), Help}`;
`CliError::Usage(line)` (the CLI appends `usage_text(argv0)`, status 2: `Unknown option: -Z`,
`Argument expected for the -c option`) and `CliError::Fatal(text)` (status 1: invalid
`PYTHONHASHSEED`, `PYTHONUTF8`, `-X utf8`, `int_max_str_digits`, `-X lazy_imports`/`PYTHON_LAZY_IMPORTS`
(`all` or `normal`), `-X pathconfig_warnings`/`PYTHON_PATHCONFIG_WARNINGS` (0 or 1),
`-X cpu_count`/`PYTHON_CPU_COUNT` (a positive C `int` or `default`; the environment is
validated first, then the first `-X cpu_count` overrides it),
`-X mp_start_method`/`X2_MP_START_METHOD` (`fork`, `spawn` or `forkserver`; x2's own setting, ADR
0169: the start method `multiprocessing` uses by default, read by x2's `multiprocessing/context.py`
from `sys._xoptions` and the environment; `configure` raises `RuntimeError` when it is given and
x2's own modules cannot be imported), `-X x2_leaves`/`X2_LEAVES` (`on` or `off`; x2's own
setting, ADR 0214: `off` sets `Invocation::leaves_off`, which keeps the `_x2_*` leaf
accelerators out of the native-module table, docs/contracts/builtins.md),
`-X native_stdlib`/`X2_NATIVE_STDLIB` (`on`, `off` or comma-separated module names; x2's own
setting, ADR 0217: `Invocation::native_stdlib`, which `configure` applies with
`import::set_native_stdlib`, keeps the named native library modules, or all, from running in
place of their source, docs/contracts/builtins.md)). UTF-8 mode
is on by default (PEP 686): `Flags::utf8_mode` is false only for `-X utf8=0`/`PYTHONUTF8=0`, and
`Flags::default()` has it on. `Flags::lazy_imports` is `-X lazy_imports=all`/`PYTHON_LAZY_IMPORTS=all`
(`sys.flags.lazy_imports` 1, else -1; the importer's initial `sys.get_lazy_imports()` mode).
`--help-env`, `--help-xoptions` and `--help-all` print help and exit. An `Invocation` holds the
`Target` (`Script(path)`, `Module(name)`, `Command(text)`, `Stdin` for `-` or nothing),
`sys.argv` (`['-c', …]`, `['-m', …]`, `['-', …]`, `['']`), `sys.path` (target entry: the
script directory's `realpath`, the current directory for `-m`, `''` for `-c`/stdin, none with
`-P`/`-I`/`PYTHONSAFEPATH`; then `PYTHONPATH`, then the standard library, absolutised and
de-duplicated as `site.removeduppaths` leaves them unless `-S`), the `VmConfig`, the
`Flags`, the `-X` options, the `-b` count, the warning options (dev-mode `default`,
`PYTHONWARNINGS`, `-W`, first occurrence kept), the integer-string limit and the record file.
Environment: unless `-E`/`-I`, `PYTHONPATH PYTHONHASHSEED PYTHONWARNINGS PYTHONOPTIMIZE
PYTHONDEBUG PYTHONUNBUFFERED PYTHONNOUSERSITE PYTHONDONTWRITEBYTECODE PYTHONSAFEPATH
PYTHONDEVMODE PYTHONUTF8 PYTHONWARNDEFAULTENCODING PYTHONINTMAXSTRDIGITS`; empty values are
unset; integer flags read text as 1.

`program::configure(vm, &invocation)` runs between `VmThread::new` and the builtins install:
it stores the `Flags` (`program::flags(vm) -> Flags`, defaults when never configured), the
`-X` dict (`program::xoptions(vm) -> PyResult<Value>`, `sys._xoptions`), the integer-string
limit and the record file. Readers: `sys.flags` (builtins `sys`), the standard streams
(`unbuffered`, `utf8_mode`), and `source::compile_options(vm) -> compiler::Options` (the `-O`
level) for scripts, imports and loaders.

`program::run(vm, &Target) -> u8` (`run_file` is its `Script` case) keeps the exit order
above. The CLI writes CPU and heap profiles after exit hooks and thread shutdown, before
exit finalizers. For a native CLI JS/TS main, the JS host delivers its exit event, then the CLI
runs Python exit hooks, writes profiles, flushes standard streams and prints requested statistics.
It terminates without an exit collection, object finalizers or interpreter drops, even with a C
extension loaded. Python mains and embedded interpreters retain their shutdown behavior. The bundled Bun test runner writes them before its fast exit. `__main__`'s namespace order
is CPython's: `__name__ __doc__ __package__ __loader__
__spec__ __builtins__` (the `builtins` module) then, for a file or stdin, `__file__`
(`'<stdin>'` for stdin) and `__cached__ = None`; `__loader__` is
`SourceFileLoader('__main__', path)` for a script, `BuiltinImporter` otherwise. `-x` blanks
the script's first line (numbering kept). `-c` compiles the text as `<string>` (no coding
cookie) and calls `linecache._register_code(code, text, '<string>')`, so tracebacks show its
lines (`traceback` reads `linecache._getlines_from_code` for `<…>` files). `-m` calls
`runpy._run_module_as_main(name, True)` (`Could not import runpy module` on failure).

`-i` sets `Flags::{inspect, interactive}`; `PYTHONINSPECT` sets `inspect`; `-X faulthandler` /
`PYTHONFAULTHANDLER` set `fault_handler`. `Invocation::path` is `sys.path` while `site` is
imported (`PYTHONPATH` made absolute, `<lib>/python314.zip`, the standard library,
`lib-dynload`); `Invocation::path0` (the target's entry) is inserted after `site` ran.
`program::locate(argv0, cwd, PATH, current_exe) -> Installation` is CPython's `getpath`:
`sys.executable` is `argv[0]` made absolute (or found on `PATH`), symlinks kept; a
`pyvenv.cfg` with `home` next to it or one level up makes its directory `sys.prefix` /
`sys.exec_prefix` and the executable's `realpath` `sys._base_executable`; `sys.base_prefix`
stays the standard library's installation (two levels above `Lib`).

A configured `run` (after `configure`) performs, before the target: `faulthandler.enable()`
when asked; the `locate` results on `sys`; `import site` unless `-S` (failure: `Fatal Python
error: init_import_site: Failed to import the site module`, status 1); `sys.path.insert(0,
path0)`. For a JS/TS main (`Target::JsSource`, or a script with a JS extension) the last two
wait for the program's first Python import (`program::ensure_site`, ADR 0215): an import of a
module neither built in nor one `site` imports itself before reading `sys.path` (`os` and its
dependencies), a `py:` import by JS outside the library or any `require("py:…")`, a `.pyc` or
directory main, interactive mode; a failure there is reported the same way and ends the
process. The banner (`Python <sys.version> on <platform>` and, with `site`, the `Type
"help", ...` line, on stderr) appears unless `-q` when no code is given and stdin is
interactive (a terminal, or `-i`). Interactive mode runs instead of a stdin program on an
interactive stdin, and after the target under `-i`/`PYTHONINSPECT`: `PYTHONSTARTUP` (unless
`-E`; `Could not open PYTHONSTARTUP` + the `OSError`), `sys.__interactivehook__`, then
`_pyrepl.main.interactive_console(mainmodule=__main__, pythonstartup=False)` on a terminal
unless `PYTHON_BASIC_REPL` (falling back to the basic loop when `_pyrepl.main` cannot be
imported), else `program::base_repl(vm) -> PyResult<()>` (also `sys._baserepl()`). Under `-i`
an uncaught exception of the target, `SystemExit` included, is printed through
`sys.excepthook`; the exit status is then the REPL's (0, or a `SystemExit`'s).

`base_repl`: prompts `str(sys.ps1)`/`str(sys.ps2)` (defaults `'>>> '`/`'... '`) on stderr
after flushing the streams; lines from `sys.stdin.readline()`; statements accumulate until
`source::input_state` says they are complete (codeop's rule: complete when the text parses,
more input while the text plus a newline parses or still needs more); each statement compiles
in `single` mode as `<stdin>`, is registered with `linecache`, runs in `__main__`
(`sys.displayhook` binds `_`); errors print through `sys.excepthook` and the loop continues;
Ctrl-C at a prompt prints `KeyboardInterrupt`; end of input prints a newline, runs pending
lines, and returns; `SystemExit` propagates.

`source::input_state(text, mode, dont_imply_dedent) -> InputState::{Parses, OpenBlock,
NeedsMore, Invalid}` and `source::check_incomplete_input(vm, text, filename, mode, flags)`
implement `PyCF_DONT_IMPLY_DEDENT` (0x200) and `PyCF_ALLOW_INCOMPLETE_INPUT` (0x4000) for
`compile()`: `_IncompleteInputError('incomplete input')` at the last line (offset its length,
`end_offset` -1), or `SyntaxError: invalid syntax` at column 0 of the last line for a block
left open by 0x200 alone. `source::syntax_error` words an open bracket as CPython does
(`'(' was never closed`).

Diagnostics options: `-v`/`PYTHONVERBOSE` (`Flags::verbose`) prints `import 'name' #
<repr(loader)>` after each module load and, from the code cache, `# <entry> matches <source>`
/ `# code object from '<entry>'`, `# code object from <source>` and `# created '<entry>'`
(CPython's interpreter-teardown `# destroy` lines are not printed); `-X importtime[=2]` /
`PYTHONPROFILEIMPORTTIME` (`Flags::import_time`) prints CPython's `import time: self [us] |
cumulative | imported package` table on stderr (level 2 adds `cached` lines; other numbers are
the fatal `config_init_import_time` error); `-X frozen_modules=on|off` is accepted without
effect (other values: CPython's fatal `bad value for option -X frozen_modules`);
`-X tracemalloc[=N]`/`PYTHONTRACEMALLOC` call `_tracemalloc.start(N)` before `site`;
`--help-env`, `--help-xoptions`, `--help-all` print CPython's texts for what x2 honours
(`Command::Print`).

Exception messages: the default `sys.excepthook` rendering and `traceback::format_exception_only`
add CPython 3.15's `TracebackException` hints, computed with the `traceback` module's helpers
(`_compute_suggestion_error`, `_get_cross_language_hint`, `_find_incompatible_extension_module`,
`_MISSING_STDLIB_MODULE_MESSAGES`; a helper that fails finds nothing): an `ImportError` with
`name_from` (set by `IMPORT_FROM` failures) `. Did you mean: 'x'?`; a `ModuleNotFoundError` for a
standard-library module replaces the message (`Standard library module 'x' was not found` or the
module's own message), under `-S` the site-initialization hint, an extension built for another
version, else `. Did you mean: 'x'?`; an `AttributeError` with `name` the cross-language hint for
`obj` (`. Did you mean '.append'?`, `. Did you mean to use a 'list' object?`) or `. Did you mean
'.x' instead of '.y'?`; a `NameError` with `name` `. Did you mean: 'x'?` and `. Did you forget
to import 'x'?` (` Or did you forget ...`) for a standard-library module. A non-ASCII suggestion
is followed by its `ascii()` form. Caret columns use 3.15's display width (`_wlen`: wide and
fullwidth 2, combining and format characters 0, ANSI escapes 0); a `SyntaxError` caret line is
spaces (tabs are no longer kept).

Code cache (ADR 0033, 0195): `source::compile_module(vm, path, filename, &Options) ->
PyResult<Gc<Code>>` compiles every module the importer loads from a source file through
`compiler::cache::{encode, decode, Blob, magic}` blobs (loaded with `vm.load_blob`) stored in `.pyc` files named as `importlib.util.cache_from_source` names them (`__pycache__/<stem>.x2-315.pyc`, ADR 0033),
under `sys.pycache_prefix`, or in the per-user cache (`$XDG_CACHE_HOME/x2/code`,
`~/Library/Caches/x2/code`, `~/.cache/x2/code`, one subdirectory per bytecode format magic;
always for the standard library); keyed by
the bytecode format magic, the source's canonical path (its directory canonicalized once per thread,
then its name), size and mtime (ns) from the `fstat` of the source opened once (a miss reads it from
that descriptor), the code filename and the
options; a lookup reads an entry's header and trailer key before its blob; entries carry a checksum and only units that pass `compiler::verify` are written (the one verification a fresh unit gets in release builds), so a matching entry is decoded strictly without re-verifying; a miss that writes nothing loads its unit directly (`code::load_owned`), without a blob; writes only when
`sys.dont_write_bytecode` is false (the command line sets it from `-B`/
`PYTHONDONTWRITEBYTECODE`; embedded interpreters keep `True`), except standard-library entries
in the per-user cache, written regardless; `X2_CODE_CACHE=0` disables
it; `source::code_cache_stats(vm) -> CodeCacheStats { hits, misses, writes }`.

For a TS/JS file, `source::compile_ts_module` first tries an absolute-path index guarded
by compiler recipe and regular-file identity (`dev`, `ino`, size, nanosecond `mtime` and
`ctime`). A packed index hit costs the source `stat` and two positioned reads of the
per-root pack (path record, then the object's extent), with no source hashing. On a miss only, the raw source bytes and
recipe select a SHA-256 content object shared by different checkouts of the same program.
The recipe includes the bytecode and TS codegen fingerprints, loader extension and JSX
options. The object is verified before writing and checksummed before loading; the loader
binds its root and children's filename and the compiler-generated import referrers to the
requested filename. Neither ordinary string literals nor relative import specifiers are
rewritten. Store layout, path-stamp publication and write controls: ADR 0195.

Blob format 11 (`compiler::cache`): `b"X2CO"`, the 64-bit magic,
a string table (count; one kind byte per string: `0` ASCII, `1` UTF-8, `2` generalised UTF-8
with a lone surrogate, bit `0x80` interned by the runtime: names and identifier-like
constants; `u32` end offsets; the bytes), then the root unit: string indices of `co_name`,
`co_qualname` and `co_filename`; seven `u32` scalars; `u32`-counted tables of fixed-size
little-endian records (code words, names as string indices, slot names, cells of 9 bytes,
attribute and global site names, call-site keyword-name constants with `NO_INDEX` =
`u32::MAX` for none, the item-site count, iterator kinds, exception entries of 16 bytes,
positions (one width flag followed by a table of seven-byte relative or twenty-byte
full-width records), loop headers, the docstring constant, live tops as `u16`); the child
count; the constants (tag byte and payload; a str constant is a string index); the children.
Python int and JS BigInt literals have distinct constant tags but the same signed word or
base-2³² limb payload. The loader materializes the proper immutable primitive once per
constant pool entry; execution needs only `LOAD_CONST`.
A `DictShape` constant records indices of earlier string constants, not a process-local shape
ID. The loader builds its immutable literal template with those exact key objects. Equal
ordered spellings can share a shape ID without changing Python key identity.
`Blob::new(bytes)` is the strict parse (every count against the bytes left, nesting at most
256, strings valid for their kind, every string, earlier-constant, name, child, keyword-name
and docstring index in range, no trailing bytes) and indexes each unit by two `u32`
offsets without copying its table spans;
`UnitView` and `ConstView` read the tables in place (`Records<'_, T, N>`). `code::load_blob`
loads the root and defers the nested units against the owned, position-independent blob.
Each table string becomes one str on demand (interned when flagged), shared by every unit
of the blob; `code::load(unit)` encodes and loads the same way.

Executable-embedded TS library and frozen Python modules use a separate image: the verified
ordinary blob followed by its build-time unit index and the index offset. The runtime borrows
both directly from the executable. This does not apply to any filesystem cache, audit fallback,
or `X2_TS_LIB` override. ASCII strings marked interned probe the runtime's weak table before
allocating. `Blob` and `Buffer` do not require the bundled MIME database until a MIME type is used.

Frozen-module precedence: on the untouched meta path the modules CPython freezes load from
the standard library before `sys.path` is searched, so a `site.py` or `os.py` beside a script
does not shadow them.

`_frozen_importlib` and `_frozen_importlib_external` (`import`): single-phase native entries,
not in `sys.builtin_module_names`, that run build-time verified bytecode of the standard
library's `importlib/_bootstrap.py` and `_bootstrap_external.py` under those names (code
filenames `<frozen importlib._bootstrap>` …). An `X2_STDLIB` override other than the pin, an
installation whose landmark records another bootstrap digest (ADR 0176) or active audit
callbacks keep the source/cache path. Both run `_setup(sys, _imp)` and
`_set_bootstrap_module` as CPython's `_install` does, without
adding Python finders; their spec origin is `frozen`. `importlib` therefore takes its
frozen-module branch, as on CPython. The other modules CPython freezes (`os`, `posixpath`,
`runpy`, `codecs`, `io`, `abc`, `stat`, `site`, `zipimport`, `importlib.util`, …) use
the standard library's source and the code filename `<frozen NAME>`; their spec is x2's own
module's (ADR 0165), else `<stdlib>/<name>.py` confirmed by one `stat` with the source loader a
`FileFinder` would give, and the directory's private finder (which lists it) only without that
file. For `site` and its
startup dependencies, an exact byte match with the pinned source can satisfy a default-option
code-cache lookup from a verified image in the executable. A source edit, nondefault
compilation options, audit hooks, verbose imports, a custom pycache prefix or a disabled
code cache leaves the regular source/cache path in charge. Every module still executes,
including `site`'s `.pth`, `sitecustomize`, and `usercustomize` processing. No CPython bytecode is read or written:
`sys.implementation.cache_tag` is `'x2-315'` (`vm::source::CACHE_TAG`, ADR 0079), so importlib's
own loaders, `py_compile` and `compileall` read and write `__pycache__/<stem>.x2-315.pyc` files of
marshalled x2 code under x2's own magic number (`vm::source::pyc_magic_number_token`); the
native importer never reads them and keeps its own code cache, described above. A spec's
`cached` is importlib's `cache_from_source(origin)`.

A standalone `.pyc` main uses the same x2 magic number and marshalled code format, but
loads the verified blob directly rather than calling its loader. It requires all 16 header
bytes, ignores flags, timestamp/hash and source size, and uses the stored optimization.
The standalone main keeps an absolute `__file__`, `__spec__ = None`, no `__cached__` and
the original `sys.argv[0]`.

### 14.2 Interpreters (`interpreters`, ADR 0089, docs/design/subinterpreters.md)

An interpreter is a `VmThread`. `vm::interpreters` holds the process registry: the main
interpreter has id 0 and no registry entry (`id_of`, `is_main`, `config_of` → `Config::MAIN`);
subinterpreters get ids 1, 2, … and are owned by the registry until `destroy` or the main
interpreter's exit (its exit hook, registered by `record_startup` from `program::configure`,
warns `remaining subinterpreters; close them with Interpreter.close()` and destroys them after
the `atexit` callbacks). Every entry remembers its root main interpreter; `list`, `lookup`,
`incref`/`decref` see only the caller's family.

- `create(caller, config, whence, requires_ref, init)` runs `VmThread::new` with the caller's
  `VmConfig` inside `caller.allow_threads`, sets the id, calls `init(child, startup)` (the
  builtins crate: `program::configure` with a copy of the caller's `Invocation`, builtins,
  `run_new_interpreter_hook` (the CLI's JIT install), `program::start_subinterpreter`), then
  releases the child's GIL and restores the caller's TLS thread state.
- `enter(caller, id, body)` claims the interpreter (`EnterError::Running` if claimed; the main
  interpreter always is), releases the caller's GIL, takes the target's GIL with the calling OS
  thread's state there (`thread_state_of(ident)`, else a new `ThreadKind::Foreign` state that is
  retired on leaving), re-anchors the target's native recursion budget at the caller's remaining
  budget (`Rt::anchor_native_stack`), runs `body`, and undoes everything. `body` must not keep
  anything that refers to the caller's heap: values cross as `builtins::stdlib::interpreters::XiData`.
- `destroy(caller, id)` attaches the same way, runs `program::finalize_subinterpreter`
  (`threading._shutdown`, exit hooks, exit-time finalizers, stream flush) and drops the box.
- `check_native_module(vm, name)` (called by `import::create_native`) raises CPython's
  `ImportError: module X does not support loading in subinterpreters` for `_curses`,
  `_curses_panel`, `_suggestions`, `_tkinter`, `_tracemalloc`, `readline` when the
  subinterpreter checks extensions, and for `faulthandler` when it also has its own GIL.
- `subinterpreters(main)`: the family's subinterpreters, newest first, as (address, GIL);
  an address is read only under that GIL taken through `Gil::inspect` (ADR 0122).

### 14.3 Remote debugging (`remote`, `gil::Gil::inspect`, ADR 0122)

- `Gil::inspect(f)`: takes the GIL without a thread state (asking the holder to drop it at its
  next safe point at once), runs `f(holder)` (the state address that held it, 0 for none) and
  releases it; `None` once the interpreter finalizes. The joined C API lock is not taken.
- `remote::threads(vm)` (unsafe: GIL held as inspector): every registered thread newest first,
  reading each registered thread’s real block;
  `ThreadView::frames()` walks `FUNC_SLOT`/caller links without allocating.
  `write_interpreter`, `write_await_chain`, `write_frames_until` encode `_remote_debugging`'s
  records into a `remote::Writer` (string table + body; `Reader` decodes); CPython's walk
  limits (1536 frames, "Too many … (possible infinite loop)") and name truncation apply.
- `remote::post_script(path, poll)` (any thread) stores a `sys.remote_exec` path and raises
  `Thread::POLL_REMOTE`; `VmThread::service_eval_breaker` (the eval-breaker sites: `hot::service`,
  `slow::service_poll`, back edges in `dunder`, JIT exits) runs `remote::run_pending_script` on
  the main interpreter's main thread (audit `cpython.remote_debugger_script`, `io.open_code`,
  `exec` in a fresh dict; failures unraisable). `VmThread::service_poll`, which natives call
  as `PyErr_CheckSignals`, leaves the bit set; blocking waits are not interrupted (CPython).
- `ThreadState::native_id()`; `VmThread::gc_frame()`: the frame that started the running
  collector-queue service (the `<GC>` frame); `coro::adapter_target` (asend/athrow → async
  generator).

## 15. Handler groups

The interpreter's handlers and the builtins fall into seven groups, A–G, each with its own
modules. Handler bodies follow §4 and slow paths §5. Each group's `pub use` lines go in
`src/ops.rs`, its `mod` lines in `src/lib.rs`, and its `install` function is called by G.
Tests run with `cargo test -p vm` (and `-p builtins`) under `X2_GC_STRESS=1`/`gc_stress: true`;
the corpus runs as `cargo x corpus <tiers> --strict` under `{--driver=match, --driver=threaded} ×
{normal, --gc-stress, --step-reenter}`.

**Types a group creates** (static types via `typeops::new_static_type`, exception classes,
helper iterator types) are registered with a `pub static NAME: TypeKey` and
`vm.register_type` in the group's install function, and found again with
`vm.registered_type`/`vm.is_registered_exact` (§2.1). Examples: E's `coroutine_wrapper`,
`async_generator_asend`, `async_generator_athrow`, `anext_awaitable`; F's `Template`,
`Interpolation`; G's `enumerate`, `zip`, `map`, `filter`, `reversed`, the callable iterator,
the stdout/stderr object types, the PEP 695 typing objects.

### (A) Data — `src/ops/data.rs` (+ `src/ops/data/`), `src/ops/arith.rs`

Opcodes: §16 column A. Loads (`LOAD_LOCAL`/`DELETE_LOCAL` with `UnboundLocalError: cannot access
local variable 'x' where it is not associated with a value`, name from `code.slot_name`),
cells (`LOAD_CELL`, `STORE_CELL`, `DELETE_CELL` with the slot/closure messages; a `Slot`
cell is `R[s]`, a `Closure(i)` cell is `tuple::item(function.closure(), i)` of the frame's
function), `LOAD_COMMON_CONST` (`vm.common_const`), the arithmetic families (add the `Vk`, `Kv`,
`IVv`, `IVk` forms and 64 one-liners; extend `fast` where it pays: `TRUEDIV`, `FLOORDIV`/`MOD`
with CPython's semantics, shifts and bitwise ops on immediates; `POW` via the slow path),
unary operators, `CMP_*` (`compare::rich_compare`, identity for `IS`), `BR_CMP_VV`/`BR_CMP_VK`
(int/float ordering via `CmpOrdering` and `CmpFlags::taken`, no switch on the id; generic path
truth-tests the rich result; `IN`/`NOT_IN` via `container::contains`; `IS`/`IS_NOT` by bits),
build operations, `LIST_APPEND`, `SET_ADD`, `DICT_SET`, `LIST_EXTEND` (`TypeError: Value after *
must be an iterable, not T`), `SET_UPDATE`, `DICT_UPDATE`, `UNPACK`, `UNPACK_EX` (CPython's
messages, outputs written only after all items are fetched), `FORMAT_VALUE`, `BUILD_STR`,
`COPY_RANGE`. Acceptance: T1 (numbers, int,
float, str, strings, list, dict, set, tuple, slicing, unpacking, format, control, truthiness,
bool, comprehensions with C), the operator parts of T2.

### (B) Calls and classes — `src/ops/calls.rs`, `src/class.rs`, `src/callables.rs`

Opcodes: §16 column B. `CALL`, `CALL_KW` (kwnames from `(*call_site(st, x)).kwnames`),
`CALL_METHOD`, `CALL_EX` via §8; `MAKE_FUNCTION` (`code::function_spec`, window inputs in flag
order then closure cells; builtins and globals from the running function; `function::new` +
`set_field`); `MAKE_CELL` (`MAKE_CELL_KEEP` keeps `R[A]`, `UNBOUND` → empty), `CELL_REF`
(`Slot(s)` → `R[s]`, `Closure(i)` → closure item); `LOAD_BUILD_CLASS` (builtins
`__build_class__` through the global site; `NameError: __build_class__ not found`);
`DICT_MERGE` (messages with `call::function_str` of the callee at `R[A-3]`).
Provides:
- `pub fn class::build_class(vm: &mut VmThread, args: &[Value], kwnames: Value) -> PyResult<Value>`:
  CPython's `__build_class__(func, name, *bases, metaclass=…, **kwds)`: `__mro_entries__`,
  metaclass calculation, `__prepare__`, body via `call::run_with_locals(vm, func, namespace)`,
  `__orig_bases__`, metaclass call, `__classcell__` checks (codegen.md §1.7).
- `pub fn class::install(vm: &mut VmThread) -> PyResult<()>`: makes zero-argument `super()` work
  by installing a `super.__init__` that, with no arguments, takes the class from the calling
  frame's `__class__` cell and the first argument from `R[param_base]` (dereferencing a cell),
  CPython's messages (`super(): no arguments`, `super(): __class__ cell not found`, `super():
  empty __class__ cell`, `super(): arg[0] deleted`), then defers to the original native
  `__init__` (obtain it once with `descr::native_def` before replacing; keep only the
  `&'static MethodDef`). The calling frame is `vm.rt.th.base` (published by the `CALL`).
- `pub fn callables::install(vm: &mut VmThread) -> PyResult<()>`: Python attributes of
  `function`, `code`, `cell` (§11).
Assumes: C's `LOAD_METHOD`/`LOAD_ATTR` for method calls; G exposes `__build_class__`.
Acceptance: T1 functions, closures, scoping, binding, defaults; T2 classes, MRO, `super`,
metaclasses, `__slots__`, `__init_subclass__`, `__set_name__` (with C and G).

### (C) Access — `src/ops/access.rs`, `src/import.rs`, `src/modules.rs`

Opcodes: §16 column C. Globals (`LOAD_GLOBAL` = frame function's `globals()` then `builtins()`,
the non-dict builtins mapping rule, `NameError: name 'x' is not defined`), names (`R[0]`
mapping), deferred-annotation loads, attributes (`attribute::getattr/setattr/delattr`),
`LOAD_METHOD` (`_PyObject_GetMethod` per codegen.md §1.5.4; writes `R[A]` and `R[A+2]` only),
items, `GET_ITER` (including the `YieldFrom` site rule and `Code::flags` `CO_ITERABLE_COROUTINE`),
`ITER_NEXT` (the loop back edge: `branch!` on an item, fall through when exhausted; quickened
iterator forms come from quickening), `IMPORT_NAME`/`IMPORT_FROM`/`IMPORT_STAR`.
Provides:
- `pub fn import::import_name(vm: &mut VmThread, name: Value, globals: Value, locals: Value, fromlist: Value, level: Value) -> PyResult<Value>`:
  the default `__import__`: modules already in `vm.modules()` (G pre-registers every
  native module), relative imports, packages, and source files from `sys.path` and the
  oracle's `Lib/`.
- `pub fn modules::install(vm: &mut VmThread) -> PyResult<()>`: `module` type attributes (§11.4).

Native import attempts use `vm.audit("import", &[name, None, sys.path, sys.meta_path,
sys.path_hooks])` after relative-name resolution and before finder/loader effects. The
name is absolute; the three `sys` values are the original objects (missing attributes use
`None`). A non-`None` hit in the interpreter's module cache emits nothing. A cache miss or
`None` entry emits before consulting the Python-visible `sys.modules`, including a rebound
mapping; an audit exception aborts immediately. Dotted parents and missing from-list
children follow the same rule. Pure Python `importlib.import_module` does not itself emit
this native event; nested builtin imports still do. Source and statically registered native
imports have no resolved extension filename, so the second argument is `None`.
Audit arguments remain rooted on the native stack while the hook runs.
Assumes: G's `builtins.__import__` may be replaced by Python code: `IMPORT_NAME` calls it when
`builtins['__import__']` is not G's original. Acceptance: T1 comprehensions, for, scoping,
globals; T2 attributes, descriptors, properties (with objects); T6 imports.

Extension modules (ADR 0056): the builtins crate calls
`import::set_extension_suffixes(capi::dynload::EXTENSION_SUFFIXES,
capi::dynload::foreign_extension_suffixes())` at start-up. The default file finder (the
pristine path hook and the fast path) then tries, as CPython's `FileFinder` does, the loadable
extension suffixes first, `.py` second, and CPython's own `.cpython-315-*.so` suffixes last, all
three through a native `_frozen_importlib_external.ExtensionFileLoader` whose
`create_module`/`exec_module` call `_imp.create_dynamic`/`_imp.exec_dynamic` (which refuse
CPython binaries by name). `FileFinder.iter_modules` recognises the loadable suffixes too.
The finder keeps CPython's directory listing: `_fill_cache()` stores the `os.listdir` names in
the set `_path_cache` (and, on the case-insensitive platforms, their lower-cased forms in
`_relaxed_path_cache`, consulted while `PYTHONCASEOK` is in `posix.environ`) whenever the
directory's `st_mtime` differs from `_path_mtime`, which `invalidate_caches()` resets to `-1`;
`find_spec` stats the directory once and then only names the listing holds. The names come
from the process's listing of the directory (`src/import/listing.rs`): read in one pass
(`getdents64` on Linux, `readdir` on macOS) into one buffer, and kept with the directory's
mtime, device and inode, so a finder of another interpreter (or a second finder of the same
directory) whose directory has that stamp reuses it instead of reading the directory again.
A listing is reused only if the directory had been unchanged for more than two seconds when it
was read, because a change within the file system's timestamp granularity can leave the stamp
as it was. A finder's `invalidate_caches()` also forgets the process's listing of its
directory.

#### (C.1) Explicit lazy imports (PEP 810; `src/import/lazy.rs`)

`IMPORT_NAME [ABC(W, R, FLG) + N]`: `R[A]` = import of name X, fromlist `R[B]`, level `C >> 2`,
mode `C & 3` as CPython 3.15's oparg bits: 0 plain (lazy only in mode `'all'` or when listed in
the module's `__lazy_modules__`, and only at module level, `f_globals is f_locals`), 1 the
`lazy` keyword, 2 never lazy (inside `try`/`except`/`finally`-exception paths, function and
class bodies, `from x import *`). The handler calls `import::import_name_flags`. A lazy import
calls `builtins.__lazy_import__` (`import::lazy_import_builtin`, the native one recognised by
entry point; missing: `ImportError: __lazy_import__ not found`), which binds a `lazy_import`
placeholder (`import::LAZY_IMPORT_TYPE`, `types.LazyImportType`; `rt.is_lazy_import`):
a root `(builtins, absolute name, fromlist)` or, from `IMPORT_FROM` on a root, a projection
`(root, attribute)`. `IMPORT_FROM` on a from-import root of a fully initialised module binds the
module's concrete attribute directly. The filter (`sys.set_lazy_imports_filter`) is called with
`(importer __name__, absolute name, fromlist)`; a false result imports eagerly.

Reification (`import::reify(vm, placeholder, name, namespace)`) happens exactly where CPython
does it: `LOAD_NAME` (locals, globals, builtins), `LOAD_GLOBAL`, `LOAD_FROM_DICT_OR_GLOBALS`,
`LOAD_FROM_DICT_OR_DEREF` (the mapping only) and the `module` type's `__getattribute__`
(including its `__getattr__` entry). The value replaces the binding when the namespace still
holds the placeholder. Dict reads (`globals()[k]`, `get`, `items`, `vars()`), `dir()` and
`object.__getattribute__` return the placeholder. Global and module-attribute caches never
specialise on a placeholder; the dict gives itself keys version 0 when a placeholder overwrites
an entry (objects §dict). Resolution runs the root's `builtins.__import__` with the current
frame's globals at level 0 (a plain dotted `lazy import a.b` imports only `a` unless the chain is
already loaded; `a.b` then loads on attribute access through the pending-children table), then
replays the projection's attributes with `IMPORT_FROM` semantics. A failure gets a cause
`ImportError: lazy import of 'NAME' raised an exception during resolution` whose traceback is the
declaring instruction, or, when the error already has a cause or context, the note
`lazy import of 'NAME' declared in FUNC at FILE:LINE`. Re-entering a placeholder that is being
resolved raises `ImportCycleError: cannot import name 'NAME' (most likely due to a circular
import)`. `sys.lazy_modules` holds every name a placeholder stands for until a module of that
name finishes loading (`_imp._set_lazy_attributes`, also called by the native importer after
every fresh load).

Provides: `import::{is_lazy, reify, init_lazy_imports, lazy_imports_all,
set_lazy_imports_all, lazy_imports_filter, set_lazy_imports_filter, set_lazy_attributes,
lazy_import_builtin, LAZY_IMPORT_TYPE}`. Deviations: ADR 0041.

### (D) Exceptions — `src/ops/exceptions.rs`, `src/exc.rs`, `src/traceback.rs`

Opcodes: §16 column D. `RAISE` (codegen.md §1.5.9; raise with `rt.raise_value`, which chains),
`RERAISE` (`unwind::reraise`), `EXC_ENTER`/`EXC_LEAVE` (`vm.top_handled`/`set_top_handled`),
`EXC_MATCH`, `EXC_GROUP_SPLIT`, `EXC_GROUP_MERGE` (`_PyExc_PrepReraiseStar`), `WITH_ENTER`,
`WITH_EXIT`, `ASSERT_FAIL`. Extends `traceback::format_exception` with exception-group
printing (`  + Exception Group Traceback …`) and CPython's caret lines.
Provides:
- `pub fn exc::exception_matches(vm: &mut VmThread, exception: Value, class: Value) -> PyResult<bool>` (`EXC_MATCH` semantics, for E's `async for` and for G).
- `pub fn exc::print_exception(vm: &mut VmThread, exception: Value)` (the default
  `sys.excepthook`, writing `format_exception` to stderr).
Acceptance: T3 (exceptions, `finally`, `with`, chaining, groups, `except*`), T1 errors.

### (E) Generators and async — `src/ops/coro.rs`, `src/coro.rs`

Opcodes: §16 column E. `YIELD` (`generator::suspend`; C = 1 values pass through), `SEND`
(exact generator/coroutine → `resume_from_send`; a plain `async_generator_asend` step →
`resume_from_asend`; a native iterator with a registered `coro::NativeSend` (asyncio's `FutureIter`, ADR 0114) → its `send` step, no `StopIteration`; else `__next__`/`send`, `StopIteration` value → jump), `RESUME` (`R[A] = None`), `GET_AWAITABLE`, `GET_AITER`, `AITER_NEXT`,
`ASYNC_WITH_ENTER`, `ASYNC_WITH_EXIT` (codegen.md §1.5.10, §1.10).
Provides:
- `pub fn coro::install(vm: &mut VmThread) -> PyResult<()>`: methods and attributes of
  `generator`, `coroutine`, `async_generator` (§11.5) built on `generator::{send,
  throw_args, close}`, the async-generator protocol objects (`asend`, `athrow`, `aclose`, `__anext__`
  awaitables, `async_generator_wrapped_value` semantics, the first-iteration hook from
  `vm.asyncgen_hooks()` and `set_finalizer`), the `coroutine_wrapper` returned by `__await__`,
  `gi_frame`/`cr_frame`/`ag_frame` via `traceback::generator_frame`, CPython 3.15's
  `gi_state`/`cr_state`/`ag_state` (`GEN_`/`CORO_`/`AGEN_` + `CREATED`, `RUNNING`, `SUSPENDED`,
  `CLOSED`, from the frame state); `athrow()` warns about the 3-argument form, runs the
  first-iteration hook, then checks its arity (1–3) when called (3.15); its private types are
  registered `TypeKey`s (§2.1). Result-type errors use `typeops::bad_result`:
  `T.__await__() must return an iterator, not coroutine`, `T.__aiter__() must return an async
  iterator, not int`.
- `pub fn coro::await_iterator(vm: &mut VmThread, value: Value) -> PyResult<Value>` (`_PyCoro_GetAwaitableIter`).
- `pub fn coro::aiter(vm, value) -> PyResult<Value>`, `pub fn coro::anext(vm, iterator, default: Option<Value>) -> PyResult<Value>` for G's `aiter`/`anext`.
Acceptance: T4.

### (F) Patterns and template strings — `src/ops/patterns.rs`, `src/template.rs`

Opcodes: §16 column F. `MATCH_SEQUENCE`/`MATCH_MAPPING` (type flags), `MATCH_KEYS`,
`MATCH_CLASS` (`code::class_pattern`, `__match_args__`, the builtin self-matching types),
`GET_LEN`, `BUILD_TEMPLATE`, `BUILD_INTERPOLATION`.
Provides: `pub fn template::install(vm: &mut VmThread) -> PyResult<()>`: the `Template` and
`Interpolation` static types (`string.templatelib`, attributes, iteration, `+`, `repr`,
`__match_args__`). Acceptance: T5 match and t-string tests.

### (G) Builtins — `crates/builtins/**`, one line in `crates/cli/src/main.rs`

`pub fn builtins::install(vm: &mut VmThread) -> PyResult<()>` called by `x2` before
`run_file`. It:
- builds the `builtins` module (`vm::module::new`) whose namespace is the dict given to
  `vm.set_builtins`; creates `sys` and `vm.set_modules(sys.modules)`; registers both and every
  native module in `sys.modules`;
- exposes every builtin type (`rt.ty(BuiltinType::…)`) and function: `print abs
  all any ascii bin bool callable chr classmethod delattr dict dir divmod enumerate filter
  float format frozenset getattr globals hasattr hash hex id int isinstance issubclass iter len
  list locals map max min next object oct ord pow property range repr reversed round set
  setattr slice sorted staticmethod str sum super tuple type vars zip __build_class__
  __import__`, the exception classes, and `exec eval compile input open breakpoint
  memoryview bytearray complex aiter anext help`;
- `print(*args, sep=' ', end='\n', file=None, flush=False)` writes `str()` of each argument to
  `sys.stdout` (`file`), whose default object writes through `std::io::stdout()` (no extra
  buffering, so nothing is lost at exit);
- minimal `sys`: `argv`, `modules`, `path`, `exit`, `getrecursionlimit`/`setrecursionlimit`
  (§3), `exception`, `exc_info` (`vm.handled_exception()`), `maxsize`, `maxunicode`,
  `version`, `version_info`, `implementation`, `platform`, `byteorder`, `stdout`/`stderr`/`stdin`,
  `intern`, `getdefaultencoding`, `flags`, `float_info`, `int_info`, `hash_info`, `_getframe`
  (`traceback::live_frame` from `vm.rt.th.base`/`th.pc`), `_getframemodulename`,
  `excepthook` (D), `displayhook`, `get_asyncgen_hooks`/`set_asyncgen_hooks`
  (`vm.asyncgen_hooks()`/`set_asyncgen_hooks`);
  `getrefcount` (no reference counts: CPython 3.15's immortal count 3221225472 for
  the objects CPython keeps immortal, else 2) and `_is_immortal`, `getallocatedblocks` (heap
  objects allocated minus collected), `_clear_internal_caches`/`_clear_type_cache` (no-ops; the
  latter warns), `_current_frames`/`_current_exceptions` (the one thread), `_debugmallocstats`
  (prints nothing), `_dump_tracelets` (an empty graph), `sys._jit`, `getdlopenflags`/
  `setdlopenflags` (`capi::dynload`); `remote_exec`/`is_remote_debug_enabled` over the
  remote-debugging channel (ADR 0122, `vm::remote`);
- installs the intrinsics (`PrintExpr`; the PEP 695 ones through a native `_typing`
  module) and common constants `all`, `any`; calls `class::install`, `callables::install`,
  `modules::install`, `coro::install`, `template::install`;
- native functions are `static MethodDef`s (`NativeFn::{NoArgs, OneArg, Positional, Keywords}`)
  made into objects with `descr::new_native_function(rt, &DEF, module)`; native types are
  `typeops::new_static_type(rt, &StaticTypeSpec { … }, bases)`; methods of vm types go through
  `vm.install_methods`;
- `globals()` is the frame function's globals at `vm.rt.th.base`; `locals()`/`vars()` use
  `traceback::frame_locals`; `super` is objects' type (zero-argument support from B);
  `__build_class__` wraps `class::build_class`; `__import__` wraps `import::import_name`.
Acceptance: T1–T3 `builtins_core` and every test using these builtins; T6.

## 16. Opcodes by group

| Group | Opcodes |
|---|---|
| Foundation (this page) | `WIDE NOP MOVE CLEAR LOAD_CONST LOAD_SMALLINT LOAD_NONE LOAD_BOOL JMP BR_TRUE BR_FALSE ENTER RETURN RETURN_NONE ADDVV` |
| A | `LOAD_LOCAL DELETE_LOCAL LOAD_CELL STORE_CELL DELETE_CELL LOAD_COMMON_CONST POS NEG INVERT NOT BOOL CMP_EQ CMP_NE CMP_LT CMP_LE CMP_GT CMP_GE CMP_IS CMP_IS_NOT CMP_IN CMP_NOT_IN BR_CMP_VV BR_CMP_VK BUILD_LIST BUILD_TUPLE BUILD_SET BUILD_DICT BUILD_STR BUILD_SLICE LIST_APPEND SET_ADD DICT_SET LIST_EXTEND SET_UPDATE DICT_UPDATE UNPACK UNPACK_EX FORMAT_VALUE COPY_RANGE`, and `SUBVV MULVV MATMULVV TRUEDIVVV FLOORDIVVV MODVV POWVV LSHIFTVV RSHIFTVV ANDVV XORVV ORVV ADDVK SUBVK MULVK MATMULVK TRUEDIVVK FLOORDIVVK MODVK POWVK LSHIFTVK RSHIFTVK ANDVK XORVK ORVK ADDKV SUBKV MULKV MATMULKV TRUEDIVKV FLOORDIVKV MODKV POWKV LSHIFTKV RSHIFTKV ANDKV XORKV ORKV IADDVV ISUBVV IMULVV IMATMULVV ITRUEDIVVV IFLOORDIVVV IMODVV IPOWVV ILSHIFTVV IRSHIFTVV IANDVV IXORVV IORVV IADDVK ISUBVK IMULVK IMATMULVK ITRUEDIVVK IFLOORDIVVK IMODVK IPOWVK ILSHIFTVK IRSHIFTVK IANDVK IXORVK IORVK` |
| B | `CALL CALL_KW CALL_METHOD CALL_EX MAKE_FUNCTION MAKE_CELL CELL_REF LOAD_BUILD_CLASS DICT_MERGE`; quickened: `CALL_PY_EXACT CALL_NATIVE CALL_METHOD_PY_EXACT` |
| C | `LOAD_GLOBAL STORE_GLOBAL DELETE_GLOBAL LOAD_NAME STORE_NAME DELETE_NAME LOAD_LOCALS LOAD_FROM_DICT_OR_GLOBALS LOAD_FROM_DICT_OR_DEREF LOAD_ATTR STORE_ATTR DELETE_ATTR LOAD_METHOD GET_ITEM SET_ITEM DEL_ITEM GET_ITEM_K SET_ITEM_K GET_ITER ITER_NEXT IMPORT_NAME IMPORT_FROM IMPORT_STAR`; quickened: `LOAD_ATTR_SLOT LOAD_ATTR_DICT STORE_ATTR_SLOT LOAD_GLOBAL_CACHED GET_ITEM_LIST_INT GET_ITEM_TUPLE_INT GET_ITEM_DICT ITER_NEXT_LIST ITER_NEXT_TUPLE ITER_NEXT_RANGE LOAD_METHOD_FUNC` |
| D | `RAISE RERAISE EXC_ENTER EXC_LEAVE EXC_MATCH EXC_GROUP_SPLIT EXC_GROUP_MERGE WITH_ENTER WITH_EXIT ASSERT_FAIL` |
| E | `YIELD SEND RESUME GET_AWAITABLE GET_AITER AITER_NEXT ASYNC_WITH_ENTER ASYNC_WITH_EXIT` |
| F | `MATCH_SEQUENCE MATCH_MAPPING MATCH_KEYS MATCH_CLASS GET_LEN BUILD_TEMPLATE BUILD_INTERPOLATION` |
| G | none (crate `builtins`) |

The compiler never emits quickened forms; they are installed at run time (`caches.md`).

## 17. Decisions made here

1. Handler bodies take `(st, o: impl Operands)`; `WIDE` runs the same bodies with wide operands
   (the generic implementation of the operation).
2. Recursion depth is counted at frame pushes, checked against `sys.getrecursionlimit()`
   (CPython's behaviour); `ENTER` keeps only the stack check; `Thread.depth` is the Python frame
   count, native nesting is limited by the native stack budget.
3. `ENTRY` and natively resumed `GEN` frames store the resumer's published PC in `ret`; a `GEN`
   frame resumed from Rust is marked by `INFO_NATIVE_RESUMER`.
4. The threaded dispatch table is a per-thread copy (`set_dispatch`), so hooks rewrite it in
   place.
5. Unassigned opcode bytes are routed to a `SystemError`-raising body (`slow::invalid_opcode`).
6. Python-visible attributes of vm types are installed after bootstrap with
   `install_methods` (bootstrap has no hook for them).
7. Runtime-private constants: `MAKE_FUNCTION` specs are immediate ints (with a shared
   environment an exact tuple of ints: that int, the environment's slot, its length, then
   the targets; `vm::environment`), class patterns tuples.
8. Context chaining happens in the unwinder for fresh exceptions only (`last_annotated`).
9. Traceback entries are `traceback` objects holding (function, pc); frame objects are
   materialised on demand, with empty `f_locals` once the frame is gone.
10. `throw()` into a never-run generator raises at its first instruction; `RESUME` stores `None`.
11. A Python-visible `method` bound to a Python function is called without native recursion
    (the receiver is prepended in the window).
12. The value stack's bottom is a sentinel frame of four zero words (no function).
13. Types created after bootstrap live in one per-thread registry keyed by `static TypeKey`s
    (open key space, O(1) lookup), not in per-group fields.
14. A generator's frame object is cached in the generator and reads its live state; a
    generator with a frame object keeps its last locals when it finishes.
