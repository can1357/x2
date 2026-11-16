# The `vm` crate: interpreter contract and work packages

Covers PLAN.md §2.5 (frames, calls, exceptions), §2.6 (code objects, caches), §2.7
(dispatch) and §2.10 (room for a JIT) as implemented in `crates/vm`, and splits the remaining
interpreter and builtins work into seven packages (§15). Read together with
[abi.md](abi.md) (values, instruction words, `St`, `Ctl`, the opcode table),
[codegen.md](codegen.md) Part 1 (what every opcode does; H1–H6), [objects-api.md](objects-api.md)
(the runtime `Rt`, error model, protocols) and [gc.md](gc.md). You should not need to open
`crates/vm/src` to code against this page. Where this page and PLAN.md disagree, PLAN.md wins,
except for the decisions listed in §17, which the orchestrator accepted.

Contents: §1 map · §2 the thread state · §3 frames and the recursion depth · §4 writing a
handler · §5 the slow-path guide · §6 WIDE · §7 routing and the drivers · §8 calls · §9 the
unwinder · §10 generators · §11 runtime objects · §12 tracebacks and frame objects · §13
rooting rules · §14 running a program · §15 work packages · §16 opcode assignment · §17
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
| `dispatch`, `ops`, `scratch`, `stack` | no | drivers and tables; handler bodies; rooted scratch slots; the stack mapping |

Handler packages add private modules under `src/ops/` and public modules under `src/` (§15).

## 2. The thread state

```rust
#[repr(C)] pub struct VmThread { pub rt: Rt, /* private */ }
```

`Rt` is the first field and `abi::Thread` is the first field of `Rt`, so the `*mut Thread` every
handler and slow path receives is also a `*mut Rt` and a `*mut VmThread`. A slow path takes
**one** of `Rt::from_thread(th)` and `VmThread::from_thread(th)`, never both; with a
`&mut VmThread` use `vm.rt` for the runtime.

| Item | Meaning |
|---|---|
| `VmThread::new(config: VmConfig) -> Result<Box<VmThread>, StartError>` | Maps the value stack, creates `Rt` with the call hook, installs the GC root source, bootstraps the builtin types, registers the vm families and layouts, creates the `traceback`/`frame` types. Boxed; never moves. |
| `unsafe VmThread::from_thread<'a>(th: *mut Thread) -> &'a mut VmThread` | Cast (the pointer came from a `VmThread`). |
| `unsafe VmThread::from_rt(rt: &mut Rt) -> &mut VmThread` | For code that receives `&mut Rt` (native methods of vm types, the hook). |
| `vm.thread_ptr() -> *mut Thread` | The pointer to hand to drivers and slow paths. |
| `vm.config() -> &VmConfig` | Start-up settings. |
| `vm.set_dispatch(&mut self, table: &[Entry; 256])` | Replaces the threaded dispatch table (D6: hooks, profilers, Phase 9 recorder). |
| `vm.load_code(&mut self, unit: &CodeUnit) -> PyResult<Gc<Code>>` | §11.1. |
| `vm.install_methods(&mut self, builtin: BuiltinType, methods: &'static [MethodDef]) -> PyResult<()>` | Adds entries to a builtin type's namespace (via `descr::from_method_def`) and refreshes its slots and version. How packages give `function`, `code`, `cell`, `module`, `generator`, … their Python-visible attributes. |
| `vm.builtins()` / `vm.set_builtins(dict: Value)` | The interpreter's `builtins` dict (`None` until G installs it). |
| `vm.modules()` / `vm.set_modules(dict: Value)` | `sys.modules` (`None` until G installs it). |
| `vm.sys_module() -> Value` / `vm.set_sys_module(&mut self, module: Value)` | The canonical `sys` module (`None` until G installs it; rooted): `print`, `input` and the `sys` internals reach `sys` through it, never through `sys.modules['sys']`, which Python code may delete or replace. |
| `vm.register_native_initializer(&mut self, name: &'static str, entry: NativeModule)`, `vm.native_initializer(&self, name: &str) -> Option<NativeModule>`, `vm.native_initializer_names(&self) -> impl Iterator<Item = &'static str> + '_` | Rust-only per-thread table of native-module initialisers (a `BTreeMap`, no GC values, never visible to Python): the import system creates a registered module on first import; the names come out sorted (`sys.builtin_module_names`). Re-registering a name replaces the entry. Types in `vm::native`: `pub type NativeInit = fn(&mut VmThread) -> PyResult<Value>`, `pub enum NativePhase { Single, Multi }` (`Copy`), `pub struct NativeModule { pub init: NativeInit, pub phase: NativePhase }` (`Copy`). |
| `vm.intrinsic(Intrinsic) -> Value` / `vm.set_intrinsic(Intrinsic, Value)` | Objects for `Constant::Intrinsic`; `UNBOUND` until installed (loading code that needs a missing one raises `SystemError: x2: intrinsic X is not installed`). `StopAsyncIteration` is pre-installed. |
| `vm.common_const(CommonConst) -> Value` / `vm.set_common_const(..)` | `LOAD_COMMON_CONST`; `AssertionError`, `NotImplementedError`, `tuple` pre-installed; G installs `all`, `any`. |
| `vm.set_signal_hook(Option<SignalHook>)`, `vm.request_async_exception(Value)` | What a poll services (§5.4). `SignalHook = fn(&mut VmThread) -> PyResult<()>`. |
| `pub type WarningHook = fn(&mut VmThread, Value, &str, usize) -> PyResult<()>`; `vm.set_warning_hook(&mut self, hook: Option<WarningHook>)`; `vm.warn(&mut self, category: Value, message: &str, stacklevel: usize) -> PyResult<()>` | `PyErr_WarnEx` from Rust. The builtins crate installs `_warnings.warn`; without a hook `warn` does nothing and returns `Ok`. `stacklevel` 1 = the innermost Python frame (`python_frames`). `Err` = an `error` filter turned it into an exception, now pending: the caller propagates it, or, where CPython's caller cannot fail (finalizers), reports it as unraisable. Every warning the vm and its packages issue goes through `warn`. |
| `pub type AuditHook = fn(&mut VmThread, &str, &[Value]) -> PyResult<()>`; `vm.set_audit_hook(&mut self, hook: Option<AuditHook>)`; `vm.audit(&mut self, event: &str, args: &[Value]) -> PyResult<()>` | `PySys_Audit` from Rust; the builtins crate installs its `sys.audit` runtime (never looked up through the mutable `sys.audit` attribute). No hook → `Ok` (one load and one branch). `Err` = an audit hook raised (pending). Foundation events: `sys.excepthook` `(hook or None, type, value, traceback)` before the uncaught-exception hook (§14; an audit `RuntimeError` silences the report, other errors are reported as `Exception ignored in audit hook`); `sys.unraisablehook` `(hook, UnraisableHookArgs)` before any set unraisable hook, the default included (§12; an audit error is written with the default output under `Exception ignored in audit hook`). Other events (`import`, …) are emitted by their owners through `vm.audit`. |
| `pub type CollectionHook = fn(&mut VmThread, &gc::HeapStats)`; `vm.set_collection_hook(&mut self, hook: Option<CollectionHook>)`; `vm.collection_baseline(&self) -> &HeapStats`; `vm.suppress_collection_notifications(&mut self, suppressed: bool)` | `gc.callbacks` for automatic collections (§5.4). The root source's `collection_finished` records a snapshot and raises `Thread::POLL_COLLECTED` (no allocation, no Python); the next poll calls the hook with the latest cumulative snapshot, no exception pending, recording suppressed during the call. Collections between two polls coalesce: the delta is `snapshot - collection_baseline()` (the baseline moves to the snapshot after the call). Installing baselines the current statistics. Suppression gates the recording only (`gc.collect()` brackets its explicit collection with it). The hook reports its own errors; leftovers are discarded. |
| `vm.is_finalizing(&self) -> bool` | `sys.is_finalizing()` (§14). |
| `vm.service_collector_queues(&mut self) -> PyResult<()>` | The collector's queues (`POLL_WEAKREF`, gc.md Phase 7 (d)): weak-reference callbacks, then every queued finalizer in queue order (generator family → `generator::finalize`; everything else → `objects::finalize::finalize`: `__del__`, buffers, files), draining work queued meanwhile; re-entrant calls return at once. Called by the poll service, by `gc.collect()` after collecting, and at exit. Registration: coroutines at creation; generators at their first suspension inside a try/with/finally (a handler covers the `YIELD`); async generators at their first suspension; objects registers instances of classes with `__del__` and buffer exporters. |
| `vm.finalize_at_exit(&mut self)` | `collect()`, service, `queue_all_finalizers()`, service (§14). |
| `vm.set_flush_hook(&mut self, hook: Option<ExitHook>)`, `vm.flush_std_streams(&mut self)` | The I/O layer's standard-stream flush, run last at exit (§14) and wherever CPython flushes. |
| `vm.driver_native_sp(&self) -> *const u8` | The innermost driver's native-stack floor for explicit `gc.collect()` (§13). |
| `VmConfig.gc_verify` (`--gc-verify`) | `HeapConfig.verify`: verify around every collection step. |
| `VmConfig.gc_stats` (`--gc-stats`), `vm.print_gc_stats(&self)`, `state::gc_stats_line(&HeapStats) -> String` | At exit, after the final flush and next to the `--cache-stats` report, exactly one stderr line the harness parses: `gc-stats minor=N major=N slices=N promoted=N peak_committed_bytes=N max_pause_us=N total_pause_us=N pause_histogram=N,N,…` (decimal integers from `HeapStats`; histogram bucket `i` counts pauses of `2**i` to `2**(i+1)` µs). |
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
| `vm.service_poll() -> PyResult<()>` | §5.4. |

`VmConfig { driver: Driver, step_reenter: bool, gc_stress: bool, quicken: Quicken, hash_seed:
Option<u64>, recursion_limit: u32, native_stack_bytes: usize, stack_bytes: usize }`, `Default`
(threaded driver, 1000, 6 MiB native budget, 64 MiB value stack). `Driver { Threaded, Match }`.
`Quicken { On, Off, DeoptStress }` is recorded for Phase 6. `StartError { Stack(io::Error),
Heap(HeapError), Bootstrap(String) }` (`Display`, `Error`).

**Handled-exception stack** (codegen.md §1.2). `ExcEntry` (`value()`, `set(&self, rt, v)`,
`clear()`, `set_owner(NonNull<GcHeader>)`): the thread owns the bottom entry; a running
generator links its own entry on top and unlinks it when it suspends or finishes.

### 2.1 The registries (`vm::TypeKey`, `vm::StateKey`, `vm::registry`)

Every type created after bootstrap — by the vm itself, by a handler package or by another
crate — that code needs again later (to make instances, for exactness checks) is registered
per thread under a `TypeKey`, a `static` declared next to the code that creates the type. This
is the only mechanism for such types; no package adds its own fields to `VmThread`.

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
first so it runs last), the Phase 7 generator finalisation.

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
| `CONT` | reserved (Phase 8) | | |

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
code. `frame::report_stack(th, roots)` is the collector's stack scan, walking the frames from
the published innermost one:
- each frame: its four header words; then `[base, base + live_top(pc))`, with `pc` the
  published `th.pc` for the innermost frame and, for every other frame, the instruction it is
  suspended in (`ret - 1`, the call's X word, for `PY` and `SEND`-resumed `GEN` frames; the
  published PC its Rust pusher left for `ENTRY` and natively resumed `GEN` frames), capped at the
  next frame's header (a zero-copy callee owns its window);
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
that collection reported, or `None`**. Hence a register that becomes live without having been
written (spare call-window header words, a destination not yet written, locals `ENTER` has not
cleared) is always safe to scan; a dead register keeps nothing alive. A too-small live top
therefore shows up as a wrong value (`None`) under `--gc-stress`, not as a dangling pointer.

**Fallback.** A frame whose PC is not inside its own code is scanned up to
`max(framesize, nargs)`: the innermost frame between `push_entry`/a generator resume and the
first `slow!` of its own code (argument binding, `ENTER`'s recursion check), and any frame
whose pusher published no PC (the module body's caller is the sentinel, so in practice only
Rust-pushed frames before their first instruction). There is no run-time cost: nothing is
cleared or recorded on the hot path; `ENTER` keeps its existing high-water compare.

**Generator images.** `YIELD` copies only the YIELD's live slots into the image and writes
`None` to the rest, so a suspended image keeps exactly the live registers (the image is traced
whole: created images hold the bound parameters and `UNBOUND`; a running generator's image is
its last suspension, traced conservatively until the next suspension or completion).

**Recursion depth.** `th.depth` counts the Python frames on the stack in every driver (the
module body is depth 1); `th.recursion_limit` is `sys.getrecursionlimit()` (default 1000). The
**frame push** counts and checks: `enter_py`, `push_entry`, every generator resume (first one
included). A push that would exceed the limit raises `RecursionError: maximum recursion depth
exceeded` in the pusher's context; the frame never exists, so it is not in the traceback (as in
CPython). **Every pop decrements**: `RETURN`/`RETURN_NONE` (all kinds), the unwinder, `YIELD`,
generator completion, `pop_entry`. `ENTER` only checks stack space (`BASE + framesize + 4 <=
stack_end`, same error) as the backstop. Native nesting (Rust → Python → Rust → …) is limited
separately by `vm.check_native_nesting()` (`RecursionError: Stack overflow (used N kB) while
calling a Python object`). `sys.setrecursionlimit(n)` must raise `RecursionError: cannot set the
recursion limit to n at the recursion depth d: the limit is too low` when `th.depth >= n`, and
`ValueError: recursion limit must be greater or equal than 1` for `n < 1` (oracle).

| Item | Meaning |
|---|---|
| `const unsafe fn frame::header(base: *mut Value, slot: isize) -> Value` | A header word (`abi::*_SLOT`). |
| `const unsafe fn frame::kbase_of(base) -> *const Value` | `KBASE` of the frame (its function's). |
| `unsafe fn frame::frame_top(base) -> *mut Value` | As above. |
| `fn frame::note_top(th: &mut Thread, top: *mut Value)` | Raise the high-water mark. |
| `unsafe fn frame::report_stack(th: *mut Thread, roots: &mut gc::Roots<'_>)` | The collector's stack scan (precise registers, above); called from the root source only. |
| `unsafe fn frame::enter_py(st: &mut St, o: impl Operands, ret_dst: usize, window: usize, nargs: usize, func: Value) -> Ctl` | Push a `PY` frame at caller slot `window` (callee already in `R[window-2]`, arguments bound), counting depth; `Ctl::Next` at the callee's `ENTER`, or `Ctl::Raise` past the limit. Fetch the X word first. |
| `unsafe fn frame::enter_py_above(st, o, function: Gc<Function>, args: &[Value], then: AfterCall) -> Ctl`, `enum AfterCall { Write(usize), Discard }`, `CONT_DISCARD` | Protocol calls without nested drivers: from an instruction with no call window (property getter/setter; `GET_ITEM`/`GET_ITEM_K` with a plain Python `__getitem__`, `SET_ITEM`/`SET_ITEM_K` with `__setitem__`, through `ops::access::python_dunder` and `slots::python_slot`). `frame::enter_operator` + `CONT_OPERATOR` (module `dunder`): the arithmetic families (plain and in place) and the value-producing rich comparisons, when the operator protocol's first step (`number::operand_call` / `compare::compare_call`) is a plain Python method of fast arity 2 and an operand's class is a heap type, push that method as a `CONT` frame whose flags encode operation and stage (bits 0–3 id, 4–6 stage, 7 compare, 8 in place, 9–13 operator) and which keeps both operands in `OPERATOR_SAVED_SLOTS` words below its header (reported by `report_stack`); its return resumes the protocol natively (`operand_resume` / `compare_resume`) with the caller innermost at the instruction, so later steps and the `TypeError` behave as in CPython, pushes `function`'s frame above the running frame's top with `args` (exactly its fast arity) and continues at its `ENTER`. `Write(r)`: a `PY` frame whose result goes to `R[r]`; `Discard`: a `CONT` frame (`CONT_DISCARD`) whose result is dropped. Tracebacks and the unwinder see the caller at the instruction (`ret - 1`). |
| `const fn frame::push_depth(th: &mut Thread) -> bool`, `const fn frame::pop_depth(th: &mut Thread)` | The counter (false = would exceed; unchanged). |
| `unsafe fn frame::return_from(st: &mut St, o: impl Operands, value: Value) -> Ctl` | F4 for every frame kind (non-`PY` frames in the generic variant, D8). |
| `fn frame::push_entry(vm, function: Gc<Function>, args: &[Value]) -> PyResult<*mut Value>` | `ENTRY` frame with `args` in its first slots; publishes it as `th.base`. |
| `unsafe fn frame::pop_entry(vm, base)` | Drop an `ENTRY` frame that will not run. |
| `vm.python_frames(&self) -> frame::PythonFrames<'_>` | Safe walk of the live Python frames from the innermost (published `th.base`/`th.pc`) outwards, yielding `frame::PythonFrame { base: *mut Value, function: Gc<Function>, pc: *const Ins }` with `offset() -> u32` (word offset; `function.code().location(offset)` is the source position). Shared by `sys._getframe(depth)` (`traceback::live_frame(vm, f.base, f.pc)`), warnings stack levels, `inspect`. Native code reached through `slow!` sees its Python caller first; empty when no Python code runs. |
| `const unsafe fn frame::caller_of(base: *mut Value) -> Option<(*mut Value, *const Ins)>` | The caller of a live frame and the instruction it is executing (the call), `None` at the bottom; the step `python_frames` takes. Safety: `base` is a live frame. |
| `enum frame::Start { At(*const Ins), RaiseAt(*const Ins) }`, `unsafe fn frame::run_nested(vm, start: Start, base) -> u64` | Run a pushed `ENTRY`/`GEN` frame in a nested driver; `RaiseAt` unwinds the pending exception first. Restores the caller's published `pc`/`base`. |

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
| **H5** | Quickened forms (Phase 6) behave exactly like their canonical opcode when guards fail. |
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

### 4.4 How the packages' bodies read

```rust
/// LOAD_ATTR A, B, C: R[A] = getattr(R[B], attr[C])            (package C)
pub unsafe fn LOAD_ATTR(st: &mut St, o: impl Operands) -> Ctl {
    let (object, name) = unsafe { (st.r(o.b()), (*attr_site(st, o.c())).name) };
    let value = slow!(st, o, load_attr(st.th, object, name));      // attribute::getattr
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// BR_CMP_VK A, B, C + X: compare R[A] with K[B], jump by X when taken  (package A)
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

/// CALL A, B, C + X:I_CALL                                         (package B)
pub unsafe fn CALL(st: &mut St, o: impl Operands) -> Ctl {
    let _site = unsafe { st.fetch() };
    unsafe { call_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE) }
}

/// BUILD_LIST A, B, C                                              (package A)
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

`poll!` services `th.poll` bits (`vm.service_poll()`), in this order: `POLL_GC` → a full
collection; `POLL_WEAKREF` (raised by the weak sweep when callbacks were queued, possibly by
that collection) → `rt.service_weakref_callbacks()`, which runs the queued callbacks (Python;
errors reported by the runtime) and clears the bit; `POLL_COLLECTED` (raised by the root
source's `collection_finished`) → the collection hook with the recorded snapshot;
`POLL_SIGNAL` → the installed `SignalHook` (G's `signal` module); `POLL_ASYNC_EXC` → raises the
exception given to `request_async_exception`. `poll!` runs inside `slow!`, so the frame is
published and rooted and no exception is pending; only a signal handler's error or the
asynchronous exception propagates.

## 6. WIDE

`WIDE`'s body calls `dispatch::run_wide`, a cold function that reads the prefix and the core
word and runs the core opcode's body with `WideOps` operands (a prefix on `WIDE` raises
`SystemError`). Every body is therefore its own generic implementation for wide operands;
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
pending tail-calls `dispatch::poll_then_next`. The `match` loop keeps its `St` in a local that
never has its address taken: it runs the fast variants (`fast_body::NAME`, inlined in optimised
builds, separate functions in debug builds so the loop's frame does not hold every body's
slots), and on a bail, raise or pending poll passes a *spill copy* of the state to the
out-of-line `run_generic`/`settle_spilled`/`poll_spilled`, then reloads from it. A bail rebuilds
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
| `fn function_str(rt, callee) -> PyResult<String>` | `_PyObject_FunctionStr` for call-error messages (`f() argument after * …`, `DICT_MERGE`). |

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
3.14.6 then warns that it was never awaited, a Phase 4 warnings item). Probed:
`eval(compile("x = 1\ny = await A()", "<s>", "exec", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT), ns)`
returns a coroutine, `'x' not in ns` until the first `send(None)`.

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
3. **Pop** (`pop_depth`): `PY` → caller at faulting PC `ret - 1`; `ENTRY` → `Exit(ERR)`; `GEN`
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
| `fn finalize(vm, object)` | `_PyGen_Finalize`: for the Phase 7 finalizer queue and shutdown. Async generator with a finalizer → called with the object; never-run coroutine → left alone (CPython's `RuntimeWarning: coroutine 'Q' was never awaited` is the branch marked `WARNINGS HOOK` in `generator::finalize`, where the Phase 4 warnings system hooks in; until then nothing is printed); else `close()`; errors unraisable. |
| `fn resume_native(vm, object, Resume) -> u64` | The primitive under the three above (exit word; read `object.state()`). |
| `unsafe fn resume_from_send(st, o, object, sent, ret_dst) -> Ctl` | `SEND` with an exact generator/coroutine delegate (fetch the X word first; check the state as `send` does). |
| `unsafe fn resume_from_iter(st, o, object, ret_dst) -> Ctl`, `INFO_ITER_RESUMER` | `ITER_NEXT_GEN`: resumes an exact generator in the current driver (no native `__next__`, no nested driver). Its `GEN` frame has `INFO_ITER_RESUMER`: a yield writes `R[ret_dst]` and continues at `ITER_NEXT`'s jump target (the loop body; the generator's own loop polls, so no poll is needed on this edge), a return continues after the instruction without a value and without `StopIteration`. Exceptions leave the frame as for `SEND` (PEP 479 included). Resumes copy only the image's live slots (`live_top(yield_pc)`), suspensions copy the YIELD's live slots back and clear only `[live, image_top)` (`GenCore::image_top`: image slots at or above it are `None`; `set_slot` raises it), both through `objects::copy_values` (fixed-size moves up to 16 values, no `memcpy` call): resume and suspend are O(live slots). Running the frame resident in its heap image was rejected on the numbers: the benchmark generators have 4–8 slot frames, so the copies are two to four 16-byte moves each way, while a heap-resident frame would change F1/F4/F8 (frames off the value stack, the stack walker, unwinder, live-top root scan and `report_stack` following links into heap images, callee frames of a running generator on the main stack above a frame that is not) for every frame walk. |
| `unsafe fn suspend(st, o, value, send_slot: usize) -> Ctl` | The `YIELD` body's work (`send_slot` = B). |
| `unsafe fn finish(st, value) -> Ctl`, `fn finish_object(vm: &VmThread, object)` | Return / exception completion. |
| `unsafe fn running(base) -> AnyGen` | Slot 0 of a resumable frame. |
| `fn alloc(rt, kind: GenKind, function: Gc<Function>) -> PyResult<AnyGen>` | Creation (the call path does it; slot 0 and parameters bound into the image). |

A narrow delegated `YIELD` (C = `YIELD_DELEGATED`, no `WIDE` prefix) saves its SEND (`yield_pc - 2`) as
the resume PC, so a send/next re-enters the delegation loop at the SEND; a `WIDE` one resumes
at the next instruction (the compiler's `JMP` back to the SEND). The loop's safepoint (D5) is
`SEND`'s own `poll!` at its start. `RESUME A, D` only stores `None` in `R[A]` (the first send must be `None`; a throw into a fresh
object never reaches it).

## 11. Runtime objects

### 11.1 `code` (`code::Code`, family `Code`, type `code`)

Fixed-size object owning out-of-line tables: `canon` (canonical words, immutable), `words`
(execution copy; quickening rewrites opcode bytes), the **K block** (`KBlockHeader` then the
constants; `KBASE = K[0]`), five cache arrays, `slot_names`, `cells`, `exceptions`,
`positions`, `loops`, `hot` (`hot[0]` entry, `hot[1+i]` loop `i`; zero, Phase 9).

```rust
#[repr(C)] pub struct KBlockHeader {     // kbase[-6] .. kbase[-1]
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
Location` (`Location::NONE` when none), `loops()`, `hot() -> *mut u16`.
Free functions: `unsafe kblock_header(kbase) -> &KBlockHeader`, `unsafe running_code(&St) ->
Gc<Code>`, `unsafe attr_site/global_site/call_site/item_site/iter_site(&St, usize) -> *mut …`,
`load(vm, &CodeUnit) -> PyResult<Gc<Code>>`, `function_spec(Value) -> FunctionSpec`,
`class_pattern(Value) -> (usize, Value)`, `fix_filename(rt: &mut Rt, code: Gc<Code>, filename:
Value) -> PyResult<()>` (`_imp._fix_co_filename`: nothing when the filename already equals
`filename`; else the code and, recursively, every code constant whose filename equals the
code's original one get `filename`, others and their children untouched; non-str →
`TypeError: _fix_co_filename() argument 2 must be str, not T`).

**Constants** (codegen.md §1.4): as listed there, plus: `Str` interned when all bytes are ASCII
letters, digits or `_`; `FrozenSet` built by calling `frozenset` on the items tuple;
`Function(spec)` is the runtime-private immediate int `inputs | base << 4 | cells << 24`
(decode with `code::function_spec`); `ClassPattern` is the tuple `(positional, keyword-name
tuple)` (`code::class_pattern`); `KwNames` and `Template` are tuples; `Intrinsic` from the
thread's table.

Python attributes (package B installs them): `co_name co_qualname co_filename co_firstlineno
co_flags co_argcount co_posonlyargcount co_kwonlyargcount co_nlocals co_varnames
co_cellvars co_freevars co_names co_consts co_stacksize co_code co_lines() co_positions()
replace() __repr__` with the derivations in the `code` module docs (`co_positions()` yields one
entry per code word; `co_code` is the little-endian canonical words).

**Bytecode attributes.** CPython bytecode is unavailable for x2 code objects: `co_code` and `_co_code_adaptive` raise
`NotImplementedError('CPython bytecode is not available for x2 code objects')`, and the deprecated `co_lnotab` warns
before raising the same error. Metadata (`co_flags`, names, counts, `co_lines()`, `co_positions()`) and the runtime
position tables remain available. The stdlib's `dis` therefore fails clearly instead of decoding foreign bytes.

### 11.2 `function` (`function::Function`, tag `Kind::Func`, one `__dict__` field)

Hot fields `kbase()`, `entry()`, `code()`; `version()`, `fast_arity()` (`NO_FAST_ARITY`);
`globals() builtins() defaults() kwdefaults() closure()`, `field(FunctionField)`. Mutation:
`function::set_field(vm, f, FunctionField, v)` (new version for `Defaults`, `KwDefaults`,
`Closure`), `function::set_code(vm, f, code)`. Creation: `function::new(vm, code, globals,
builtins) -> PyResult<Gc<Function>>` (name/qualname/doc from the code, `__module__` from
`globals['__name__']`, `__type_params__ = ()`, `__annotations__` UNBOUND = not computed).
`unsafe frame_function(func: Value) -> &Function` reads a frame's function unchecked.
`FunctionField { Globals Builtins Defaults KwDefaults Closure Name QualName Doc Module Annotate
Annotations TypeParams }`. Python attributes (package B): the table in the `function` module
docs (`__code__` checks the free-variable count, `__defaults__` tuple or `None`, …, `__dict__`
via `objects::typeops::SUBTYPE_DICT`, `__get__` → `descr::new_bound_method`, `__repr__`
`<function Q at 0x…>`).

**Globals** are a dict or a dict subclass (`types.FunctionType(code, DictSubclass(...))`
works; `__module__` is read from the dict's storage). CPython 3.14.6 semantics for a dict
subclass as globals, which package C implements: `LOAD_GLOBAL` (and the globals step of
`LOAD_NAME`/`LOAD_FROM_DICT_OR_GLOBALS`) uses the mapping protocol when globals or builtins is
not an exact dict, so an overridden `__getitem__` runs and `__missing__` answers (a value
found that way is final; builtins are not consulted); `STORE_GLOBAL`/`DELETE_GLOBAL` use the
dict storage directly (`__setitem__`/`__delitem__` overrides do not run); `LOAD_NAME`,
`STORE_NAME`, `DELETE_NAME` on a module body whose locals mapping is that subclass use its
`__getitem__`/`__setitem__`/`__delitem__`. Exact dicts take the direct dict paths.

### 11.3 `cell` (`cell::ClosureCell`, family `Cell`)

`get() -> Value` (`UNBOUND` empty), `is_empty()`, `cell::set(rt, cell, v)`, `cell::new(rt,
contents) -> PyResult<Gc<ClosureCell>>`. Python (package B): `cell_contents` (get/set/delete;
`ValueError: Cell is empty`), `cell(…)`, comparisons, `__repr__`.

### 11.4 `module` (`module::Module`, family `Module`, `__dict__` = field 0)

`module::new(rt, name) -> PyResult<Gc<Module>>` (namespace with `__name__`, `__doc__`,
`__package__`, `__loader__`, `__spec__`), `module::alloc(rt, ty)`, `module::namespace(m) ->
Gc<Dict>`. Attribute access is the generic one (finds the namespace field). Python (package C):
read-only `__dict__`, `__init__(name, doc=None)`, PEP 562 `__getattr__` fallback with
`AttributeError: module 'm' has no attribute 'x'`, `__dir__`, `__repr__`.

### 11.5 Generators (`generator::{Generator, Coroutine, AsyncGenerator}`, `AnyGen`)

`GenCore` + inline slot image of `framesize` values. Accessors: `state() -> GenState
{Created, Suspended, Running, Finished}`, `flags()/set_flags()` (`ASYNC_RUNNING`,
`ASYNC_HOOKS_INITED`, `AWAITED` belong to E), `pc() yield_pc() send_slot() nslots()`, `func()`,
`name() qualname()`, `finalizer()`, `exc()`. `AnyGen::downcast(v)`, `kind() -> GenKind`,
`value()`, `slots()`, `set_slot(rt, i, v)`, `set_name`, `set_qualname`, `set_finalizer`,
`frame()`/`set_frame(rt, v)` (the cached frame object; use `traceback::generator_frame`),
`set_state`, `delegate() -> Option<Value>`. `GenKind::{of(&Code), builtin(), noun()}`.
Python attributes (package E): the table in the `generator` module docs.

## 12. Tracebacks and frame objects (`traceback`)

A traceback is a chain of `traceback` objects (fields: next, function, pc), the entry recorded
last first. Derived on access: `tb_next` (settable, loop-checked), `tb_lineno` (position table;
`None` for line 0), `tb_lasti = 2 * pc`, `tb_frame` (made once, cached). `frame` objects:
`f_code f_globals f_builtins f_locals f_lineno f_lasti f_back f_trace clear() __repr__`. A
frame reached through a traceback has empty `f_locals` and `f_back = None`.

`traceback::init` registers the ready traceback type with `vm.rt.set_traceback_type(traceback)`
as well as the VM type registry's `TRACEBACK_TYPE` key. The objects runtime roots that type
and validates both `e.with_traceback(value)` and `e.__traceback__ = value`: only `None` or
instances of the registered traceback type are accepted; otherwise they raise
`TypeError: __traceback__ must be a traceback or None`. `with_traceback` returns `e`.
`del e.__traceback__` raises `TypeError: __traceback__ may not be deleted`, without changing
the field. Before interpreter registration the objects-only runtime accepts only `None`.

| Item | Meaning |
|---|---|
| `fn new_entry(vm, next: Value, function: Value, pc: u32) -> PyResult<Value>` | What the unwinder records. |
| `fn generator_frame(vm: &mut VmThread, object: AnyGen) -> PyResult<Value>` | `gi_frame`/`cr_frame`/`ag_frame`: the same frame object on every call while the generator is created, suspended or running (made on first access, cached in the generator), `None` once finished. Its attributes read the generator's live state: `f_locals` a fresh snapshot of the image (of the stack frame while running); `f_lineno`/`f_lasti` the first instruction before the first resume, the suspended `YIELD`, the executing instruction while running, the last `YIELD` once finished; `f_back` the resumer's frame while running, else `None`; `clear()` closes a fresh generator, raises `RuntimeError: cannot clear a suspended frame` / `cannot clear an executing frame`, drops a finished one's locals. A generator whose frame object exists keeps its last locals when it finishes. `live_frame` returns this object for a running generator's frame. |
| `static TRACEBACK_TYPE`, `static FRAME_TYPE: TypeKey` | The two types (§2.1). |
| `unsafe fn live_frame(vm, base, pc: *const Ins) -> PyResult<Value>` | `sys._getframe`: frame objects for a live frame and all callers, `f_locals` snapshots. |
| `unsafe fn frame_locals(vm, base) -> PyResult<Value>` | `locals()`: the namespace of module/class bodies, else a snapshot dict (cells dereferenced). |
| `fn exception_field(rt, e, Name) -> PyResult<Value>`, `fn set_exception_field(rt, e, Name, v) -> PyResult<()>` | `__traceback__ __cause__ __context__ __suppress_context__` through `BaseException`'s own descriptors. |
| `fn format_exception(vm, e) -> String` | CPython's uncaught-exception text (chains, `Traceback (most recent call last):`, `File "…", line N, in name` + source line, repetition cut-off, `SyntaxError` location, qualified type line, notes). |
| `fn write_unraisable(vm, context: Value)` | `PyErr_WriteUnraisable(context)`: as below with no message; default output `Exception ignored in: <repr(context)>` + the exception. |
| `fn write_unraisable_message(vm: &mut VmThread, context: Value, message: &str)` | `PyErr_FormatUnraisable(message)` (`context` = the hook's `object`, `None` for plain `FormatUnraisable`): takes the pending exception (nothing pending → nothing happens) and calls `sys.unraisablehook` (looked up on `vm.sys_module()`) with a `sys.UnraisableHookArgs` (`exc_type exc_value exc_traceback err_msg object`, type key `UNRAISABLE_HOOK_ARGS_TYPE`); a missing/`None` hook or `sys.__unraisablehook__` itself → `write_default_unraisable`; a hook that raises → default output `Exception ignored in sys.unraisablehook: <repr(hook)>` + the hook's error. Nothing is pending afterwards. |
| `fn report_unraisable_exception(vm: &mut VmThread, exception: Value, context: Value, message: &str)` | The same for an exception already taken (not pending); empty `message` = none. The runtime's unraisable hook uses it. |
| `fn write_default_unraisable(vm, exception: Value, message: Value, context: Value)` | CPython's default hook output on stderr: with `context`, `<message>: <repr(context)>` (or `Exception ignored in: <repr>`), else `<message>:`, then `format_exception`. G's `sys.__unraisablehook__(args)` calls it with the argument's fields. |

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
  `crate::scratch::rooted(cx, len, |cx, slots| …)` (`cx` is `&mut Rt` or `&mut VmThread`) or an
  `abi::RootRange` (G1).
- **The driver floor (explicit `gc.collect()`).** `frame::run_nested` captures the callee-saved
  registers (`gc::NativeFloor`) when it enters a driver and publishes the snapshot's address
  as `vm.driver_native_sp()`; an explicit `gc.collect()` scans the native stack only from
  there upward (`Heap::collect_with_native_floor`), so stale spills in the frames below cannot
  keep garbage alive. Invariant that makes it sound: **between a driver's entry and a native
  function called through a slow path, no native frame holds a heap value that is not also
  in the value stack (the frame's registers, the call window), a code constant, or a
  registered root (`RootRange`, `scratch::rooted`, `Rt::report_roots` fields)**. The frames
  this covers: `dispatch::execute` and the handlers (state pointers only), every `slow!` slow
  path and the call paths (`call::call_slow`/`call_ex_slow`, `objects::call::call`,
  `descr::call_native`), and the native function itself up to its `gc.collect()`. Values
  those frames create and pass on must be rooted before the native runs (a `CALL_EX`
  keyword-name tuple, a class call's fresh instance (kept in `R[B-3]`), an argument array
  built from a bound method and its receiver). Implicit collections (allocation, polls)
  still scan the whole native stack.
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
- `--gc-stress` collects at every allocation; every package tests under it.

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
`__name__ __doc__ __package__ __loader__ __spec__ __file__ __cached__ __builtins__` and an entry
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
CPython 3.14.6's `atexit` callbacks see `False`, objects finalised at shutdown (Phase 7) see
`True`.

**Exit order** (CPython 3.14.6, probed): the module body ends → the standard streams are
flushed (`flush_io`: `run_file` flushes Rust's stdout and stderr) → an uncaught exception's
traceback (or `SystemExit` handling) → the exit hooks (`vm.run_exit_hooks()`: `atexit`
callbacks last-registered first, each failure reported as `Exception ignored in atexit
callback <repr>:` + traceback through `sys.unraisablehook`, then the I/O layer's final flush)
→ exit. Exit hooks never change the status: a callback raising `ValueError` or `SystemExit(5)`
leaves 0 after a normal end, 3 after `sys.exit(3)`, 1 after an uncaught exception. The hooks
also run after a compile error and when the file cannot be opened. Dropping the `VmThread` afterwards runs only its teardown hooks (§2.1); exit hooks never run twice.
`x2 [--driver=match|threaded] [--gc-stress] [--no-quicken] [--deopt-stress] [--step-reenter]
FILE.py` reads `PYTHONHASHSEED`. G adds `builtins::install(&mut vm)?` in `run_program`
(`crates/cli/src/main.rs`) before `run_file`.

## 15. Work packages

Every package: owns only its files; writes handler bodies per §4 and slow paths per §5;
tests with `cargo test -p vm` (and `-p builtins`) under `X2_GC_STRESS=1`/`gc_stress: true`;
reports the `pub use` line(s) for `src/ops.rs`, the `mod` lines for `src/lib.rs`, and any
`install` function G must call. Acceptance is the corpus run by the integrator:
`cargo x corpus <tiers> --strict` under `{--driver=match, --driver=threaded} × {normal,
--gc-stress, --step-reenter}`. Everything may assume the foundation (this page), objects-api,
codegen.md Part 1, and the other packages' functions listed here with their stated semantics.

**Types a package creates** (static types via `typeops::new_static_type`, exception classes,
helper iterator types) are registered with a package-owned `pub static NAME: TypeKey` and
`vm.register_type` in the package's install function, and found again with
`vm.registered_type`/`vm.is_registered_exact` (§2.1). Examples: E's `coroutine_wrapper`,
`async_generator_asend`, `async_generator_athrow`, `anext_awaitable`; F's `Template`,
`Interpolation`; G's `enumerate`, `zip`, `map`, `filter`, `reversed`, the callable iterator,
the stdout/stderr object types, the PEP 695 typing objects.

**Phase 3 (Gate 3: T1–T3):** A, B, C, D, G (core). **Phase 4 (T4–T7):** E, F, and the Phase 4
parts of C (file-based imports) and G (native stdlib modules).

### (A) Data — `src/ops/data.rs` (+ `src/ops/data/`), `src/ops/arith.rs` (taken over)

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
`COPY_RANGE`. Provides to others: nothing beyond its bodies. Acceptance: T1 (numbers, int,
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
iterator forms in Phase 6), `IMPORT_NAME`/`IMPORT_FROM`/`IMPORT_STAR`.
Provides:
- `pub fn import::import_name(vm: &mut VmThread, name: Value, globals: Value, locals: Value, fromlist: Value, level: Value) -> PyResult<Value>`:
  the default `__import__`. Phase 3: modules already in `vm.modules()` (G pre-registers every
  native module); otherwise `ModuleNotFoundError: No module named 'x'`. Phase 4: relative
  imports, packages, source files from `sys.path` and the oracle's `Lib/`.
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
globals; T2 attributes, descriptors, properties (with objects); T6 imports (Phase 4).

### (D) Exceptions — `src/ops/exceptions.rs`, `src/exc.rs`, `src/traceback.rs` (taken over)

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
(exact generator/coroutine → `resume_from_send`; else `__next__`/`send`, `StopIteration` value →
jump), `RESUME` (`R[A] = None`), `GET_AWAITABLE`, `GET_AITER`, `AITER_NEXT`,
`ASYNC_WITH_ENTER`, `ASYNC_WITH_EXIT` (codegen.md §1.5.10, §1.10).
Provides:
- `pub fn coro::install(vm: &mut VmThread) -> PyResult<()>`: methods and attributes of
  `generator`, `coroutine`, `async_generator` (§11.5) built on `generator::{send,
  throw_args, close}`, the async-generator protocol objects (`asend`, `athrow`, `aclose`, `__anext__`
  awaitables, `async_generator_wrapped_value` semantics, the first-iteration hook from
  `vm.asyncgen_hooks()` and `set_finalizer`), the `coroutine_wrapper` returned by `__await__`,
  `gi_frame`/`cr_frame`/`ag_frame` via `traceback::generator_frame`; its private types are
  registered `TypeKey`s (§2.1).
- `pub fn coro::await_iterator(vm: &mut VmThread, value: Value) -> PyResult<Value>` (`_PyCoro_GetAwaitableIter`).
- `pub fn coro::aiter(vm, value) -> PyResult<Value>`, `pub fn coro::anext(vm, iterator, default: Option<Value>) -> PyResult<Value>` for G's `aiter`/`anext`.
Acceptance: T4 (Phase 4).

### (F) Patterns and template strings — `src/ops/patterns.rs`, `src/template.rs`

Opcodes: §16 column F. `MATCH_SEQUENCE`/`MATCH_MAPPING` (type flags), `MATCH_KEYS`,
`MATCH_CLASS` (`code::class_pattern`, `__match_args__`, the builtin self-matching types),
`GET_LEN`, `BUILD_TEMPLATE`, `BUILD_INTERPOLATION`.
Provides: `pub fn template::install(vm: &mut VmThread) -> PyResult<()>`: the `Template` and
`Interpolation` static types (`string.templatelib`, attributes, iteration, `+`, `repr`,
`__match_args__`). Acceptance: T5 match and t-string tests (Phase 4).

### (G) Builtins — `crates/builtins/**`, one line in `crates/cli/src/main.rs`

`pub fn builtins::install(vm: &mut VmThread) -> PyResult<()>` called by `x2` before
`run_file`. It:
- builds the `builtins` module (`vm::module::new`) whose namespace is the dict given to
  `vm.set_builtins`; creates `sys` and `vm.set_modules(sys.modules)`; registers both and every
  native module in `sys.modules`;
- exposes every builtin type (`rt.ty(BuiltinType::…)`) and function; T1–T3 first: `print abs
  all any ascii bin bool callable chr classmethod delattr dict dir divmod enumerate filter
  float format frozenset getattr globals hasattr hash hex id int isinstance issubclass iter len
  list locals map max min next object oct ord pow property range repr reversed round set
  setattr slice sorted staticmethod str sum super tuple type vars zip __build_class__
  __import__` and the exception classes; then the rest (`exec eval compile input open breakpoint
  memoryview bytearray complex aiter anext help`) in Phase 4;
- `print(*args, sep=' ', end='\n', file=None, flush=False)` writes `str()` of each argument to
  `sys.stdout` (`file`), whose default object writes through `std::io::stdout()` (no extra
  buffering, so nothing is lost at exit);
- minimal `sys`: `argv`, `modules`, `path`, `exit`, `getrecursionlimit`/`setrecursionlimit`
  (§3), `exception`, `exc_info` (`vm.handled_exception()`), `maxsize`, `maxunicode`,
  `version`, `version_info`, `implementation`, `platform`, `byteorder`, `stdout`/`stderr`/`stdin`,
  `intern`, `getdefaultencoding`, `flags`, `float_info`, `int_info`, `hash_info`, `_getframe`
  (`traceback::live_frame` from `vm.rt.th.base`/`th.pc`), `_getframemodulename`,
  `excepthook` (D), `displayhook`, `get_asyncgen_hooks`/`set_asyncgen_hooks`
  (`vm.asyncgen_hooks()`/`set_asyncgen_hooks`; Phase 4);
- installs the intrinsics (`PrintExpr`; Phase 4: the PEP 695 ones through a native `_typing`
  module) and common constants `all`, `any`; calls `class::install`, `callables::install`,
  `modules::install`, `coro::install`, `template::install`;
- native functions are `static MethodDef`s (`NativeFn::{NoArgs, OneArg, Positional, Keywords}`)
  made into objects with `descr::new_native_function(rt, &DEF, module)`; native types are
  `typeops::new_static_type(rt, &StaticTypeSpec { … }, bases)`; methods of vm types go through
  `vm.install_methods`;
- `globals()` is the frame function's globals at `vm.rt.th.base`; `locals()`/`vars()` use
  `traceback::frame_locals`; `super` is objects' type (zero-argument support from B);
  `__build_class__` wraps `class::build_class`; `__import__` wraps `import::import_name`.
Acceptance: T1–T3 `builtins_core` and every test using these builtins; T6 (Phase 4).

## 16. Opcode assignment

| Owner | Opcodes |
|---|---|
| Foundation (landed) | `WIDE NOP MOVE CLEAR LOAD_CONST LOAD_SMALLINT LOAD_NONE LOAD_BOOL JMP BR_TRUE BR_FALSE ENTER RETURN RETURN_NONE ADDVV` |
| A | `LOAD_LOCAL DELETE_LOCAL LOAD_CELL STORE_CELL DELETE_CELL LOAD_COMMON_CONST POS NEG INVERT NOT BOOL CMP_EQ CMP_NE CMP_LT CMP_LE CMP_GT CMP_GE CMP_IS CMP_IS_NOT CMP_IN CMP_NOT_IN BR_CMP_VV BR_CMP_VK BUILD_LIST BUILD_TUPLE BUILD_SET BUILD_DICT BUILD_STR BUILD_SLICE LIST_APPEND SET_ADD DICT_SET LIST_EXTEND SET_UPDATE DICT_UPDATE UNPACK UNPACK_EX FORMAT_VALUE COPY_RANGE`, and `SUBVV MULVV MATMULVV TRUEDIVVV FLOORDIVVV MODVV POWVV LSHIFTVV RSHIFTVV ANDVV XORVV ORVV ADDVK SUBVK MULVK MATMULVK TRUEDIVVK FLOORDIVVK MODVK POWVK LSHIFTVK RSHIFTVK ANDVK XORVK ORVK ADDKV SUBKV MULKV MATMULKV TRUEDIVKV FLOORDIVKV MODKV POWKV LSHIFTKV RSHIFTKV ANDKV XORKV ORKV IADDVV ISUBVV IMULVV IMATMULVV ITRUEDIVVV IFLOORDIVVV IMODVV IPOWVV ILSHIFTVV IRSHIFTVV IANDVV IXORVV IORVV IADDVK ISUBVK IMULVK IMATMULVK ITRUEDIVVK IFLOORDIVVK IMODVK IPOWVK ILSHIFTVK IRSHIFTVK IANDVK IXORVK IORVK` |
| B | `CALL CALL_KW CALL_METHOD CALL_EX MAKE_FUNCTION MAKE_CELL CELL_REF LOAD_BUILD_CLASS DICT_MERGE`; Phase 6: `CALL_PY_EXACT CALL_NATIVE CALL_METHOD_PY_EXACT` |
| C | `LOAD_GLOBAL STORE_GLOBAL DELETE_GLOBAL LOAD_NAME STORE_NAME DELETE_NAME LOAD_LOCALS LOAD_FROM_DICT_OR_GLOBALS LOAD_FROM_DICT_OR_DEREF LOAD_ATTR STORE_ATTR DELETE_ATTR LOAD_METHOD GET_ITEM SET_ITEM DEL_ITEM GET_ITEM_K SET_ITEM_K GET_ITER ITER_NEXT IMPORT_NAME IMPORT_FROM IMPORT_STAR`; Phase 6: `LOAD_ATTR_SLOT LOAD_ATTR_DICT STORE_ATTR_SLOT LOAD_GLOBAL_CACHED GET_ITEM_LIST_INT GET_ITEM_TUPLE_INT GET_ITEM_DICT ITER_NEXT_LIST ITER_NEXT_TUPLE ITER_NEXT_RANGE LOAD_METHOD_FUNC` |
| D | `RAISE RERAISE EXC_ENTER EXC_LEAVE EXC_MATCH EXC_GROUP_SPLIT EXC_GROUP_MERGE WITH_ENTER WITH_EXIT ASSERT_FAIL` |
| E | `YIELD SEND RESUME GET_AWAITABLE GET_AITER AITER_NEXT ASYNC_WITH_ENTER ASYNC_WITH_EXIT` |
| F | `MATCH_SEQUENCE MATCH_MAPPING MATCH_KEYS MATCH_CLASS GET_LEN BUILD_TEMPLATE BUILD_INTERPOLATION` |
| G | none (crate `builtins`) |

The compiler never emits quickened forms; they are installed at run time (`caches.md`).

## 17. Decisions made here

1. Handler bodies take `(st, o: impl Operands)`; `WIDE` runs the same bodies with wide operands
   (PLAN §2.6 asks for "the operation's generic implementation").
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
7. Runtime-private constants: `MAKE_FUNCTION` specs are immediate ints, class patterns tuples.
8. Context chaining happens in the unwinder for fresh exceptions only (`last_annotated`).
9. Traceback entries are `traceback` objects holding (function, pc); frame objects are
   materialised on demand, with empty `f_locals` once the frame is gone.
10. `throw()` into a never-run generator raises at its first instruction; `RESUME` stores `None`.
11. A Python-visible `method` bound to a Python function is called without native recursion
    (the receiver is prepended in the window).
12. The value stack's bottom is a sentinel frame of four zero words (no function).
13. Types created after bootstrap live in one per-thread registry keyed by `static TypeKey`s
    (open key space, O(1) lookup), not in per-package fields.
14. A generator's frame object is cached in the generator and reads its live state; a
    generator with a frame object keeps its last locals when it finishes.
