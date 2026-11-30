# Subinterpreters

Status: batches S1–S4 implemented (`target/x2-w15`), S5 (C API per interpreter, ADR 0113) on
disk; S6 and S7 done (threads landed with ADR 0088, `InterpreterPoolExecutor` passes CPython's
tests). Record:
[ADR 0089](../adr/0089-subinterpreters-one-vmthread-per-interpreter.md). This document says what
state an interpreter owns in x2, how CPython 3.15's `_interpreters`, `_interpqueues`,
`_interpchannels` and `concurrent.interpreters` map onto it, which process-global state assumes one
runtime (full inventory, §4), the cross-interpreter data rules (§6), and the batches (§9).

Citations are `path:line` as of Nov 17 22:00. Every CPython behaviour quoted was measured on the
oracle (3.15.2, probes under `target/scratch/Interp/p*.py`) or read in CPython 3.15.2's
`Modules/_interpretersmodule.c`, `Modules/_interpqueuesmodule.c`, `Python/crossinterp.c`.

## 1. Decision in one paragraph

An interpreter is a `VmThread` (`crates/vm/src/state.rs`). It already owns everything CPython's
*isolated* configuration (`use_main_obmalloc=False`, `gil='own'`) gives a subinterpreter: its heap,
its builtin type objects, its intern table, method cache, module table, builtins, `sys`, its JIT
engine and code areas, its GIL and thread registry (ADR 0088). A subinterpreter is a second boxed
`VmThread` in the same process, created by `_interpreters.create` from the creating interpreter's
start-up configuration, owned by a process registry (`crates/vm/src/interpreters.rs`), and run on
the *calling* OS thread: `exec`/`call` release the caller's GIL (`allow_threads`, a release point),
attach the OS thread to the target (take its GIL, switch its active thread state), run, detach,
re-take the caller's GIL. No object is ever shared between heaps: values cross as
interpreter-neutral Rust data (`XiData`, §6), exactly the role of CPython's `_PyXIData_t`.

## 2. What is per interpreter

| State | x2 | CPython 3.15 (isolated) | Note |
|---|---|---|---|
| GC heap, allocation, collection | per `Rt` (`objects/src/runtime.rs:195`) | per interpreter obmalloc, per-interpreter GC | one heap per interpreter; a collection never sees another heap's objects; the conservative native scan of a shared OS stack ignores addresses outside its own heap |
| Builtin ("static") types `int`, `str`, … | per heap (`Rt.types`, bootstrapped by `Rt::bootstrap`) | one static `PyTypeObject` per process with per-interpreter `tp_dict`/subclasses | `id(int)` differs between x2 interpreters; nothing else observable |
| Interned strings, identifiers | per `Rt` (`runtime.rs:213`) | per interpreter, static strings shared | |
| Method cache, type versions | per `Rt` (`mro.rs:114`, `Rt.next_type_version`) | per interpreter | |
| `sys.modules`, builtins, `sys`, `__main__` | per `VmThread` | per interpreter | |
| Native module state | `StateKey` slots in `VmThread.states`; slot *numbers* are process-wide (`registry.rs:30-34`), values per interpreter | per-module state | the counters only number slots, so they stay global |
| Type registry (`TypeKey`) | as `StateKey` | | |
| JIT engine, mcode areas, traces | per `VmThread` (`state.rs` `jit`) | per interpreter (no JIT) | `gil.rs:31` `CODE_EPOCH` is process-wide on purpose (x86-64 instruction sync) |
| GIL, thread registry | per `VmThread` (`gil::Gil`, `threads::Threads`) | per interpreter with `gil='own'` | `'shared'` (legacy config) is accepted and reported, but x2 still gives the interpreter its own GIL (§8) |
| Recursion limit, switch interval | per `VmThread` | per interpreter | oracle: both 1000 / 0.005 in a fresh sub |
| Signals, signal handlers | main interpreter's main thread | same | §5 |
| `atexit` | per interpreter (`atexit.callbacks` StateKey); runs at `destroy` | same | oracle: `atexit` callbacks of a sub run when it is destroyed |
| C API binding | per interpreter that loads an extension; one C API lock (ADR 0113) | per interpreter | §7 |

## 3. `concurrent.interpreters` on x2

`concurrent/interpreters/__init__.py` and `_queues.py` (3.15 stdlib, unchanged) need `_interpreters`
(`create(reqrefs=True)`, `list_all(require_ready=True)`, `get_current`, `get_main`, `whence`,
`incref`, `decref`, `is_running`, `destroy(restrict=True)`, `set___main___attrs`, `exec`, `call`,
the `WHENCE_*` constants and the three exception classes) and `_interpqueues` (all functions plus
`_register_heap_types`). `concurrent.futures.InterpreterPoolExecutor` adds OS threads
(`concurrent/futures/interpreter.py`: one worker thread per interpreter) and is therefore also gated
on TODO §1.

### 3.1 `_interpreters` API (measured)

| Function | Behaviour (oracle) |
|---|---|
| `get_main()`, `get_current()` | `(0, WHENCE_RUNTIME=1)` in the main interpreter; `(id, 5)` in one made by `create` |
| `create(config='isolated', *, reqrefs=False)` | ids 1, 2, … never reused; `whence` `WHENCE_STDLIB=5`; config name `''`/`default`/`isolated`/`legacy`/`empty` or an object whose `__dict__` holds the fields; `ValueError: unsupported config name '...'`, `TypeError: bad config ...` |
| `new_config(name='isolated', /, **overrides)`, `get_config(id, *, restrict=False)` | `types.SimpleNamespace(use_main_obmalloc, allow_fork, allow_exec, allow_threads, allow_daemon_threads, check_multi_interp_extensions, gil)`; isolated = `False, False, False, True, False, True, 'own'`; legacy = `True, True, True, True, True, False, 'shared'`; empty = all false, `'default'` |
| `list_all(*, require_ready=False)` | list of `(id, whence)`, main first |
| `destroy(id, *, restrict=False)` | `InterpreterError: cannot destroy the current interpreter`; `InterpreterError: interpreter running` while another thread runs it; unknown id `InterpreterNotFoundError: unrecognized interpreter ID N` |
| `exec(id, code, shared={}, *, restrict=False)` | `code`: `str` (compiled as `<script>`; a `SyntaxError` is raised in the *caller*), a function or code object with no arguments, no closure and returning nothing (`ValueError: code with args not supported`, `closures not supported`, `code that returns a value is not a script`), anything else `TypeError: unsupported script <repr>`; `shared` items bound in the target's `__main__` first (non-shareable: `NotShareableError: <repr> does not support cross-interpreter data`, raised before running). Returns `None` or an exception snapshot (§3.2). `SystemExit` and `KeyboardInterrupt` are captured too. Into a running interpreter: `InterpreterError: interpreter already running` |
| `run_string(id, script, shared={}, *, restrict=False)`, `run_func(id, func, shared={}, *, restrict=False)` | `exec` restricted to a string / a function or code |
| `call(id, callable, args=(), kwargs={}, *, preserve_exc=False, restrict=False)` | returns `(result, None)` or `(None, snapshot)`; the callable crosses as a stateless function (marshalled code, §6.3) else pickled; args, kwargs and result cross with full fallback (shareable, else pickle) |
| `set___main___attrs(id, updates, *, restrict=False)` | binds shareable values only |
| `is_shareable(obj)` | true for exactly the registered types: `None`, `bool`, `int`, `float`, `str`, `bytes`, `tuple` (checked per item only when converted), `memoryview`, plus types registered by `_interpqueues`/`_interpchannels`; false for subclasses (`class S(str)` → false) |
| `is_running(id, *, restrict=False)`, `whence(id)` | |
| `incref(id, *, implieslink=False, restrict=False)`, `decref(id, *, restrict=False)` | reference counting of interpreters created with `reqrefs=True`; the last `decref` destroys |
| `capture_exception(exc=None)` | the snapshot of `exc` (or the exception being handled) |

At exit, remaining subinterpreters are destroyed after the main interpreter's `atexit` callbacks,
preceded by `<sys>:0: RuntimeWarning: remaining subinterpreters; close them with Interpreter.close()`.

### 3.2 Exception snapshot

`types.SimpleNamespace(type=SimpleNamespace(__name__, __qualname__, __module__), msg=str(exc),
formatted=<format_exception_only, last line, no newline>, errdisplay=<full traceback, no trailing
newline>)`. Lines of `<script>` show no source (not in `linecache`); a `__main__` class reports
`__module__='__main__'`; `concurrent.interpreters` exceptions report
`'concurrent.interpreters.InterpreterError: ...'` in `formatted`.

### 3.3 Inside a subinterpreter (measured)

`__main__` holds `__builtins__` (the module), `__doc__`, `__loader__` (`BuiltinImporter`),
`__name__`, `__package__`, `__spec__`; `sys.argv`, `sys.path` (with the script directory),
`sys.warnoptions`, `sys.flags` are the *start-up* values of the process (later changes in the main
interpreter are not seen); `site` is imported; `sys.stdout` is a fresh `TextIOWrapper` on fd 1 with
`write_through=True`; `threading.current_thread()` is `MainThread`; `os.chdir` affects the process.
Isolated-config refusals: `os.fork()` → `RuntimeError: fork not supported for isolated
subinterpreters`; daemon threads → `RuntimeError: daemon threads are disabled in this
(sub)interpreter`; `signal.signal`/`set_wakeup_fd` → `ValueError: ... only works in main thread of
the main interpreter`; `syslog.openlog` → `RuntimeError: subinterpreter can't use syslog.openlog()`,
`syslog.syslog` before the main interpreter opened it → `RuntimeError: subinterpreter can't use
syslog.syslog() until the syslog is opened by the main interpreter`; importing `faulthandler`,
`_tracemalloc`, `_suggestions`, `readline`, `_curses`, `_curses_panel`, `_tkinter` →
`ImportError: module X does not support loading in subinterpreters`; `socket.getdefaulttimeout()`
is per interpreter.

## 4. Inventory: process-global state (grep of `static` in `crates/{vm,objects,gc,jit,builtins,capi}`)

Legend: **P** process-wide by nature, no change; **M** main interpreter only (CPython the same);
**I** becomes per interpreter; **X** switched at attach/detach; **C** C API (§7).

### 4.1 `crates/vm`

| Where | What | Fix |
|---|---|---|
| `gil.rs:31` `CODE_EPOCH` | machine-code write epoch | P |
| Main block’s wait word | the wake word signals poke | M: the signal bridge targets its interpreter’s registered main block |
| `gil.rs:39` `SIGNAL_DEFERRED` | signal for the main thread | M |
| `gil.rs:58,60` TLS `CURRENT`, `HOLDS` | the thread state this OS thread runs; holds a GIL | X: attach sets the target's state, detach restores the caller's; `HOLDS` follows the release/take pairs |
| `gil.rs:63` TLS `SEEN_EPOCH` | | P |
| `registry.rs:30-34` `NEXT_*_SLOT` | slot numbering for `TypeKey`/`StateKey`/per-thread keys | P (numbers only; values per interpreter) |
| `threads.rs:34` `NEXT_SERIAL` | thread serials | P |
| `tracemalloc.rs:81` TLS `STATE` | tracing state of "the interpreter on this thread" | M: `_tracemalloc` refuses subinterpreters (as CPython); while a subinterpreter runs on a traced thread its allocations are not traced (its heap has no hook) |
| `frame.rs:285` `POISON_DEAD` | `--gc-verify` mode | P (process flag; subinterpreters inherit the config) |
| `import.rs:2394` `EXTENSION_SUFFIXES`, `source.rs:956-964` cache paths, `source.rs:1195` `NEXT` | immutable configuration, temp names | P |
| `program.rs:1825` `LINE_EDITOR` | the terminal's line editor | M (`readline` refuses subinterpreters) |
| `class.rs:238` `ORIGINAL_SUPER_INIT` | `&'static MethodDef` | P |
| `state.rs` `VmThread::new` → `gil::set_current_thread_state`, `set_main_wait` | a new interpreter makes itself current | X: `create` restores the caller's TLS and releases the new GIL |
| `RtLocal` native stack anchor (`objects/runtime.rs:275-300`) | anchored where the state was bound | X: attach re-anchors the target with the caller's remaining budget (same OS stack) |

### 4.2 `crates/objects`, `crates/gc`, `crates/jit`

| Where | What | Fix |
|---|---|---|
| `objects/format/compact.rs:85` TLS `FLOAT_TEXT` | scratch | P |
| `gc/heap.rs:1611` `RELEASED`, `gc/test_fixture.rs:59` | tests | P |
| `gc/mapping.rs:36` `NEXT_HINT` | mmap address hints | P |
| `gc/native_stack.rs` stack base cache | per OS thread | P (same OS stack for both interpreters) |
| `jit/asm/mod.rs:310` `NO_CLEAR`, `jit/helpers.rs:371` `TABLE`, `jit/record/mod.rs:3910` `REASONS` | env flag, immutable table, debug set | P |
| `Rt` hooks (`set_capi_hooks`, import, unraisable, codec, warning) | per `Rt` | already per interpreter |

Nothing in the core runs on a hidden "current runtime": every operation receives `&mut Rt`
(`objects/runtime.rs:3`), which is why two runtimes already coexist in the JIT tests.

### 4.3 `crates/builtins`

| Where | What | Fix |
|---|---|---|
| `stdlib/signal/bridge.rs:14-20` `OWNER`, `POLL`, `PENDING`, `WAKEUP_*` | process signal delivery to one poll word | M: only the main interpreter claims the bridge (`signal.rs:244`); others get CPython's `ValueError` from `require_owner` (`signal.rs:153`) |
| `stdlib/faulthandler.rs:80-122` `OWNER`, `FATAL_*`, `WATCHDOG` | process signal handlers | M: refused in isolated subinterpreters (CPython: no per-interpreter-GIL slot); legacy subinterpreters share the process state as in CPython |
| `stdlib/syslog.rs:21` `OPENED` | process `openlog` identity | M with CPython's three `RuntimeError`s |
| `stdlib/ctypes/mod.rs:247` TLS `CURRENT` | runtime of the innermost foreign call | X-safe already (saved/restored around each call); the fallback to `capi::rt()` (`:300`) and `ensure_capi` (`:306`), `call.rs:411` must test that the C API is bound to *this* runtime (`capi::is_bound`) |
| `stdlib/ctypes/mod.rs:244` TLS `ERRNO` | ctypes errno | P (per OS thread, as CPython) |
| `stdlib/socket.rs:33` `DEFAULT_TIMEOUT` | `socket.setdefaulttimeout` | I: a `StateKey` |
| `stdlib/select/kqueue.rs:27` `FORK_GENERATION` | fork counter | P |
| `stdlib/lsprof.rs:194` `ORIGIN`, `stdlib/scproxy.rs:70` `API` | clock origin, dylib handle | P |
| `stdlib/thread.rs:1227` `_is_main_interpreter` | always true | I: asks the registry |
| `stdlib/imp.rs:299` `_override_multi_interp_extensions_check` | always "main interpreter" error | I: works in subinterpreters (CPython returns the old value) |
| `io.rs:164,215` line editor through `capi::pyos` | uses the C API's state | guarded by `capi::is_bound(rt)` |

### 4.4 `crates/capi` (all **C**, §7)

`lib.rs:81-87` `RT`, `STATE`, `BOUND_VM`; `runtime.rs:257-260` `RUNTIME`, `POLL`; `runtime.rs:1650`
`PENDING`; `runtime.rs:1855` `PATH_CONFIG`; `runtime.rs:2207` `EXIT_FUNCS`; `cfunction.rs:98`,
`descr.rs:118,121`, `dynload.rs:163,165` TLS registries; `dynload.rs:142` `DLOPEN_FLAGS`;
`module.rs:103` `LAST_MODULE_INDEX`; `context.rs:56` `CONTEXT_HOOKS`, `pyos.rs:47` `OS_HOOKS`
(process hooks: P); `eval.rs:284` `FUNC_NAMES`; `mem.rs:48-72` allocator domains (P, as CPython's
runtime-wide allocators); `tracemalloc.rs:22` `BLOCKS`; the static C objects: `statics.rs:68-87`
singletons and small ints, `types/builtin.rs:215,293,320` and `exceptions.rs` (70) static type
objects, `context.rs:24-38`, `capsule.rs:34`, `datetime.rs:134-137` (`PyDateTime_CAPI`, `TIMEZONE`),
`alloc.rs:1023`, `pyos.rs:280-293`, `globals.rs:23-81`, `import.rs:63-80`, `tuple.rs:730`.

## 5. Main-interpreter-only state (decision for TODO "Process-global module state")

As CPython: signal handlers, `set_wakeup_fd`, `faulthandler` (refused in isolated
subinterpreters), `syslog.openlog`/`closelog`, the line editor, `_tracemalloc`, and the C API until
S5. `socket`'s default timeout becomes per interpreter. The refusal list of native modules in
isolated subinterpreters is CPython's (§3.3): `faulthandler`, `_tracemalloc`, `_suggestions`,
`readline`, `_curses`, `_curses_panel`, `_tkinter`, enforced at native-module import when the
running interpreter's config has `check_multi_interp_extensions` and `gil='own'`.

## 6. Cross-interpreter data

### 6.1 `XiData`

An enum of owned Rust data, never a `Value`: `None`, `Bool`, `Int` (small or `BigInt`), `Float`,
`Str(String)` (surrogates kept as WTF-8 bytes), `Bytes(Vec<u8>)`, `Tuple(Vec<XiData>)`,
`Buffer(ShareBuffer)`, `Queue(qid)`, `Function(marshalled code, name, qualname, defaults)`,
`Pickled { bytes, main_file }`. Conversion from a `Value` happens in the source interpreter; the
`Value` in the target is built after attaching. Both conversions may run Python (pickle), so the
source side converts *before* releasing its GIL and the target side builds *after* taking its own.

### 6.2 Shareable types and fallback

`is_shareable` answers from the exact type: `NoneType`, `bool`, `int`, `float`, `str`, `bytes`,
`tuple`, `memoryview` and the registered queue/channel types; subclasses are not shareable.
`XIDATA_ONLY` (exec's `shared`, `set___main___attrs`, `put(fallback=0)`) converts registered types
only and raises `NotShareableError: <repr> does not support cross-interpreter data`; a tuple
converts item by item. `FULL_FALLBACK` (`call` arguments and result, queues by default) tries the
registered conversion, then for functions §6.3, then pickle (`pickle.dumps(obj)` in the source,
`pickle.loads` in the target).

### 6.3 Functions and pickled `__main__` objects

A function crosses as its code (x2's `marshal` of code objects, ADR 0079) when CPython's
`_PyFunction_GetXIData` accepts it (no closure; its globals are only read for builtins); the target
builds a function over its own `__main__` namespace. Otherwise it is pickled. Unpickling a
`__main__.X` reference the target's `__main__` lacks runs the source interpreter's `__main__`
file under the module name `<fake __main__>` and takes `X` from it, as CPython does (the probe
re-ran the whole script inside the subinterpreter; scripts guard with `if __name__ == '__main__'`).

### 6.4 `memoryview` and buffers

A `memoryview` crosses as a `CrossInterpreterBufferView` in the target that exposes the source
object's memory. `_x_pin` keeps the memoryview (and so its export) in the source's
`_interpreters.pins` dict under a process-unique token and describes the export (address,
length, readonly, item size, format, shape, strides); `_x_view` builds the native view type over
that memory (its `BufferProcs` export the description) and returns `memoryview(view)`. Each view
shares an `Arc<AtomicBool>` with an entry in the process-global pin list; the view's payload
sets it when the collector frees the view (no allocation, no Python). The source drops released
pins on its next `_x_pin`/`_x_run` and forgets all its pins at teardown (CPython uses a pending
call into the owning interpreter). As in CPython, a view must not outlive the interpreter that
owns its memory.

### 6.5 `_interpqueues`

Process-global registry (a `Mutex`) of queues by id (from 1, never reused) holding `XiData` items,
each tagged with the interpreter that put it and its unbound op (`1` remove, `2` error, `3`
UNBOUND); `create(maxsize, unboundop=-1, fallback=-1)` (`ValueError: unsupported unboundop N`),
`destroy`, `list_all` → `[(qid, unboundop, fallback)]`, `put`, `get` → `(obj, None)` or
`(None, unboundop)` for an item whose interpreter was destroyed, `bind`/`release` reference counts,
`get_count`, `get_maxsize`, `is_full`, `get_queue_defaults`, `_register_heap_types(queuetype,
emptyerror, fullerror)` (per interpreter: a `Queue` crossing becomes the target interpreter's
registered class called with the qid; empty/full raise the registered classes:
`QueueEmpty: queue 1 is empty`). Errors: `QueueNotFoundError: queue N not found` (subclass of
`QueueError(RuntimeError)`, `__module__` `concurrent.interpreters`). Destroying an interpreter
applies the unbound ops to its items. Blocking is in Python (`_queues.py` polls with `time.sleep`).

### 6.6 `_interpchannels`

`crates/builtins/src/stdlib/interpchannels.rs`: a process-global registry (`Mutex`, ids from 0,
newest first in `list_all`) of channels holding `XiData` items with their interpreter and unbound
op, and per-interpreter send/recv ends; close, `close(force=True)`, closing-until-drained and
release follow `_interpchannelsmodule.c` with its error codes (ChannelNotFound/Closed/Empty/
NotEmpty, `__module__` `_interpchannels`). A blocking `send` waits for the receiver on a
`Condvar` in 20 ms slices with the caller's GIL released, servicing signals between slices.
`ChannelID` is a glue class (int-like, `send`/`recv` end views, finalizer releasing the
channel), `ChannelInfo` a struct sequence built in Rust; ids and registered end types cross as
registered classes (`_register_end_types`). Destroying an interpreter releases its ends and
applies its items' unbound ops.

## 7. C API per interpreter (ADR 0113)

Every interpreter that loads an extension gets a *binding* (`crates/capi/src/binding.rs`): its
`CapiState`, the runtime area's `RuntimeState` and `PyInterpreterState`, its `GilShared` values
and its copies of the *regions*. An interpreter that never loads one has no binding and pays
nothing.

- **One C API lock**, made by the second binding of the process (a process binding one
  interpreter never has it). The second binding joins the first binding's GIL
  (`vm::gil::Gil::join_from`, waiting for that GIL with the new lock held) and its own
  (`Gil::join`); later bindings join their own: every take of a joined GIL then also takes the C
  API lock and runs the binding switch; every release releases it first. Interpreters with
  extensions run one at a time; interpreters without keep their own GIL. Lock order: own GIL,
  then the C API lock (the one exception is `join_from`, whose GIL's threads do not take the
  lock yet). A waiter on the C API lock asks the holder to drop it through the holder's poll
  word. After `fork()` the bound interpreters join a fresh lock, held by the forking thread when
  its interpreter is bound.
- **Switching** (`binding::on_take`, only when the lock passes to another binding): the
  regions are saved into the binding that ran last and the new binding's contents (or the
  pristine bytes) are copied in; `RT`/`STATE`/`BOUND_VM`, `runtime::RUNTIME` and the `GilShared`
  key are published; the OS thread's `THIS`/`ATTACHED` records become those it has in the new
  binding (`runtime::sync_thread`).
- **Regions** are static C memory with per-interpreter contents, registered with their
  pristine bytes before the first write: every static type object bound by `bind_static`
  (builtins and adopted statics) or readied by `PyType_Ready`, each `PyExc_*` pointer, the
  `datetime` C API table and kept `timezone` type, each Argument Clinic `_PyArg_Parser`
  (its cached keyword tuple), and (ADR 0205) the writable static data sections of multi-phase
  extension images without `Py_MOD_PER_INTERPRETER_GIL_SUPPORTED` promoted when loaded in a
  non-checking subinterpreter (snapshotted at `dlopen` before `PyInit_*`/`PyModExport_*`;
  GIL-released calls from promoted images pin the C API lock to the active binding). An
  extension's static type is readied once per interpreter that uses it.
- **Loading** (`dynload.rs`): in a subinterpreter, a module known to be single-phase is refused
  at once; otherwise the library is opened, a PEP 793 export hook runs in the subinterpreter,
  and a `PyInit_*` hook runs in the main interpreter (`vm::interpreters::enter_main`, binding
  it if needed). A single-phase result is fixed up and cached there and refused in the
  subinterpreter; a definition is turned into a module in the subinterpreter after the
  `Py_mod_multiple_interpreters` check (`vm::interpreters::allows_extension`). An init function
  that fails is reported as unraisable in the main interpreter and the subinterpreter gets
  `ImportError: failed to import from subinterpreter due to exception`.
- **Interpreter end**: a teardown hook registered last (so it runs first) calls `m_clear` and
  `m_free` of every live module with state hooks (`module::finalize_all`); the runtime area's
  teardown frees its records; the binding's teardown drops the static type records, puts the
  pristine region contents back, leaves the C API lock and frees the `GilShared` values.
- **States**: `PyInterpreterState` per binding (`id` = interpreter id, own dict);
  `PyInterpreterState_Head`/`Next` list the bound interpreters newest first and the main one
  last (CPython's order); `PyGILState_Ensure` from a thread without a thread state adopts it
  into the main interpreter; pending calls and signal checks belong to the main interpreter.
- **Not provided**: `Py_NewInterpreter*`/`Py_EndInterpreter` (embedding code switching its own
  thread between interpreters) keep their error status; single-phase modules are refused also
  in legacy subinterpreters (objects cannot be shared between heaps).

## 8. Running another interpreter

`vm::interpreters::enter(caller, target, body)`:

1. In the caller, holding its GIL: convert inputs to `XiData`; mark the target running
   (`InterpreterError: interpreter already running` if it is).
2. `caller.allow_threads(|| …)`: the caller's GIL is released (other caller threads run; the
   caller's values on this OS stack above the published floor stay scanned).
3. Attach: save the TLS current state; take the target's GIL with this OS thread's state in the
   target (`thread_state_of(ident)`, else a new `Foreign` state, registered and bound after the take
   as `threads.rs::run` does); select that stable block and set TLS; re-anchor the target's native stack budget
   at the caller's remaining budget.
4. Build inputs in the target, run `body`, convert outputs to `XiData`.
5. Detach: run the thread exit hooks and retire a state attach created; release the target's GIL;
   restore the TLS; leave `allow_threads` (re-take the caller's GIL); build outputs in the caller.

`call` makes the call itself from Rust with no Python frame in the target, as CPython does, so
frame-less builtins resolve against `__main__`: in a subinterpreter `globals()`, `locals()`,
`dir()`, `eval()` and `exec()` with no frame use `__main__`'s namespace (`builtins/src/scope.rs`;
the main interpreter keeps x2's empty dict).

Creating an interpreter runs `VmThread::new` with the creating interpreter's `VmConfig`, copies its
start-up record (`program::STARTUP`, flags, `-X` options, the install options: argv, initial path,
warnoptions, bytes-warning level) value by value into the new heap, installs builtins, runs the
`new interpreter` hook the embedder registered (the CLI installs the JIT), runs CPython's sub start-
up (bytecode policy, `sys.executable`, `site`, `sys.path[0]`; a `node:worker_threads` worker's
interpreter leaves the last two to its first Python import, ADR 0215) and creates `__main__`; then it
releases the new GIL and restores the caller's TLS. Destroying attaches, runs
`threading._shutdown`, the exit hooks (`atexit`), the exit-time finalizers, drops the `VmThread`
(teardown hooks, JIT engine, heap) and detaches. The legacy config's `gil='shared'`,
`use_main_obmalloc=True` are reported but not honoured (own heap and GIL always: nothing can be
shared between x2 heaps anyway); its permissive flags (`allow_fork`, `allow_exec`,
`allow_daemon_threads`, no extension check) are honoured.

`node:worker_threads` (ADR 0194) builds on this unchanged: a `Worker` is an isolated
subinterpreter its parent's thread creates, enters with `_interpreters.exec` (running
`_x2.run_js_worker`) and destroys. What crosses between the heaps is interpreter-neutral Rust
data on an `internal:worker` channel (a plain-data graph, or serialized bytes with shared buffer
stores and transferred storage or endpoints), not `XiData`; `terminate()` uses the target thread's stop request
(`VmThread::set_stop_request`).

## 9. Batches

Each batch compiles on both targets and keeps the corpus green.

| Batch | Content | Files |
|---|---|---|
| S1 | registry, identity, attach/detach, create/destroy; main-only globals (signal claim, capi refusal, ctypes/io `is_bound`, `_tracemalloc`/faulthandler/… refusal, syslog rules, socket timeout per interpreter, `_thread._is_main_interpreter`) | `vm/src/interpreters.rs` (new), `program.rs` (sub start-up), `capi/src/{lib,dynload}.rs`, `builtins/src/stdlib/{signal,syslog,socket,thread,imp,ctypes}`, `vm/src/import.rs` (refusal hook) |
| S2 | `_interpreters` complete (§3.1), `XiData` without buffers and pickle | `builtins/src/stdlib/interpreters.rs`, `crossinterp.rs` (new) |
| S3 | pickle fallback, function sharing, `<fake __main__>` | `crossinterp.rs` |
| S4 | `_interpqueues` | `builtins/src/stdlib/interpqueues.rs` (new) |
| S5 | C API per interpreter (§7), supersedes ADR 0071 §1 fully | `crates/capi` |
| S6 | `_interpchannels`, `CrossInterpreterBufferView` | new files |
| S7 | `InterpreterPoolExecutor`, `call_in_thread` (needs TODO §1 threads) | none beyond S1–S4 |

## 10. Testing

`corpus/t6/interpreters/` blessed against the oracle (API, exceptions, snapshot, sharing matrix,
queues, inside-sub environment, refusals); CPython's `test_interpreters` and
`test_concurrent_futures.test_interpreter_pool` from the 3.15.2 tarball on the frozen build; numpy's
`TestSubinterpreterTeardown`. Memory: CPython costs ≈2.7 MiB RSS and 3.5 ms per isolated
subinterpreter (10 subs: 17.3 → 44.4 MiB); x2's per-interpreter cost is measured in the TODO entry.
