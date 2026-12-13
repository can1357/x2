# Native builtins and standard library integration

Covers native builtins and standard library integration.

Crates that must obey this contract: `builtins`, `vm`, `objects`.

Supporting research: `reports/06-calls-control.md` §3–4; `reports/03-tables-dicts.md` §3–4; `reports/00-synthesis.md`. This contract wins wherever research disagrees.

- Native functions receive `(th, args: *const Value, nargs, kwnames)` pointing into the caller's stack window and return a `Value` or `Value::ERR`.
- Dunder dispatch goes through per-type slot tables filled at class creation and refreshed on type mutation.
- Pure-Python stdlib modules are loaded from the pinned CPython 3.14 `Lib/` directory unchanged. Their C accelerators are reimplemented natively in `crates/builtins` as needed.

## Declaring Rust natives: `#[native]` (ADR 0201)

`vm::binding::native` exposes a Rust function, or a struct with its impl block, to Python,
JavaScript or both. The reference with every parameter type is the module documentation of
`crates/vm/src/binding.rs`; the macro is `crates/pybi`. `vm::native::predicates`
(`math.isfinite`/`isFinite`, `math.isnan`/`isNaN`), `Math.imul` and `Math.hypot` use it, and
`crates/builtins/tests/native_class.rs` drives an `EventEmitter` class from both languages.

```rust
#[native(py = "isfinite", js = "isFinite", pure)]
pub fn is_finite(x: f64) -> bool { x.is_finite() }

#[native(module = "events")]
pub struct EventEmitter { listeners: Value, max_listeners: Cell<u32> }

#[native]
impl EventEmitter {
    #[constructor]
    fn new(rt: &mut Rt) -> PyResult<Self> { .. }
    fn on(&self, rt: &mut Rt, event: Gc<Str>, listener: Value) -> PyResult<&Self> { .. }
    fn emit(&self, rt: &mut Rt, event: Gc<Str>, args: &[Value]) -> PyResult<bool> { .. }
    #[getter]
    fn max_listeners(&self) -> u32 { .. }
}
```

- **Registration is explicit.** A function yields `name::PY` and `name::JS` (`MethodDef`s for
  the language's existing table); a class yields `Type::PY` and `Type::JS`, whose
  `install(vm)` creates the class once per interpreter and returns it. Nothing is installed
  as a global, and neither language's namespace gains the other's names.
- **Languages and names.** Both languages unless the attribute names `py` or `js`. Python
  sees the Rust name, JavaScript its camelCase form; `py = "..."`/`js = "..."` rename.
- **Each export keeps its language's rules.** Python: exact positional arity, no keywords,
  `__index__`/float protocol/truth test, a generated `__text_signature__` and the doc comment
  as `__doc__`. JavaScript: missing arguments are `undefined`, extras ignored, `ToNumber`/
  `ToInt32`/`ToString`/`ToBoolean`, `length` is the fixed parameter count. `validate` checks
  instead of converting and runs no guest code. Use the Clinic binder for Python signatures
  with keywords or defaults.
- **No copies.** `Value` passes unchanged, `Gc<Str>` is the VM string, a trailing `&[Value]`
  is a slice of the caller's argument slots, `&T` and `&self` borrow the payload in place.
- **`pure`** (functions of `f64`/`bool`/`i32`/`u32`): one unboxed machine entry shared by both
  languages. Quickened `CALL_NATIVE`/`CALL_METHOD_NATIVE` and the JIT tiers pass immediates to
  it and box nothing; any other argument takes the ordinary entry. The body must be
  deterministic and must not read mutable state, write, raise, panic or call back. A Python
  integer parameter never accepts a float on the typed path. The trace recorder inlines
  `isfinite`/`isFinite` and `isnan`/`isNaN` for immediate numbers instead of calling the entry.
- **Classes.** The struct's fields are its GC trace (`Value`, `Gc<T>`, scalars, `Cell` of a
  scalar, `Option`s and arrays of those); a destructor or another field type needs a
  hand-written `NativeObject` and `ClassInfo`. Methods take `&self`: guest code re-enters
  them. A guest value a method replaces is a `Slot` field, stored with `slot.set(rt, this,
  value)`: the method also takes `this: This` (after `&self`), the instance whose barrier the
  store runs; `set_immediate` stores `null`/`undefined`/booleans/small numbers without one.
  Growing state lives in a guest collection the payload points to. The Python class and the
  JavaScript class of one type are distinct classes over the same payload type.
- **Subclassing is opt-in.** A class is sealed (payload inside the instance, built by
  `__new__`, no subclasses) unless its struct says `#[native(subclass)]`. A subclassable
  class is a static type with `object`'s layout plus one hidden field pointing to the object
  that holds the payload, as `Map` and `Set` keep their tables. `__new__` allocates an
  instance of the class being constructed and `__init__` runs the Rust constructor, so it
  gets the arguments of `super().__init__(...)` or `super(...)`. A payload is attached once:
  a second `__init__` raises `TypeError`, and so does a method on an instance whose subclass
  never ran it. `Self` results are instances of the class itself, never of a subclass.
  Cost: one more allocation per instance and one more load per method call. Its instances
  also have a `__dict__`, so guests add own properties and shadow methods
  (`parser.free = ...`).
- **Open classes** (`#[native(js, open, module = "...", fields = [...], extends = Base |
  base = path)]` on an impl block over a unit struct; ADR 0200, `binding::open`): a
  JavaScript heap class without a payload, built as a TS class body is (`type()` +
  `mark_class`), so `class X extends Readable` keeps inline values. Methods take
  `this: This` first and run on any receiver (an ES5 object, a mixin's function); a function
  without `this` is a static (`#[native(class)]` puts a `this`-taking one on the
  constructor). `#[constructor]` takes `this` and is the class's `__init__`, also run by ES5
  `F.call(obj, ...)`; an object it returns replaces that call's result. Methods are
  enumerable unless `#[native(hidden)]`, accessors are not unless `#[native(enumerable)]`;
  `#[native(alias = "on")]` adds a key for the same function, `js = "[Symbol.iterator]"`
  keys by a well-known symbol, and `#[native(setup)] fn setup(rt, class, prototype)` adds
  data properties before the members are defined. `#[native(leaf)]` or
  `#[native(leaf(reads, writes))]` on a member without positional parameters declares its
  body a leaf as in a Python open class (below): a trace then reads a constructor's accessor
  with such a getter by one call of it. `fields` names the own properties the
  initializer creates (inline storage). Node's `EventEmitter`, streams, `net` and `http`
  classes (`js_runtime::node`) are open classes over sealed state records.
- **Python open classes** (`#[native(py, open, module = "...", name = "Outer.Inner", bases =
  [Type, "module.Name"], metaclass = ..., firstlineno = N, fields = [...])]` on an impl
  block over a unit struct; ADR 0218, `binding::PyOpenClass`): the class of a ported library
  module (docs/roadmap/stdlib-in-rust.md, "What a port is"). `Type::PY.create(vm)` builds it
  as its class statement does: the bases resolved (another open class or a payload class by
  type, which `install`s it, or an attribute of a module, imported then: a Python class,
  another port's, `builtins.dict`, `io.BufferedIOBase`, `_socket.socket`,
  `builtins.Exception`), `__mro_entries__` applied, the explicit or derived metaclass, its
  `__prepare__`, then `__module__`, `__qualname__`, `__firstlineno__`, `__doc__` (the impl
  block's doc comment), the members in declaration order and `__static_attributes__`
  (`fields`) stored through the namespace's `__setitem__`, then `metaclass(name, bases,
  namespace)`, whose `type.__new__` runs `__set_name__` and `__init_subclass__`. Each
  `create` makes a new class (a port's `exec` calls it, so `reload` rebuilds the classes);
  `install` returns the interpreter's latest, building it once. The class is an ordinary
  heap class: assignable attributes, subclasses, multiple inheritance with Python classes.
  Instances have no payload: state lives in instance attributes under the upstream names.
  A payload class (`subclass` on its struct) may only be the root of a hierarchy upstream
  never mixes with another payload-carrying base; `type()` refuses two such bases.
  - Members: a function taking `this: This` is a `method_descriptor` whose definition is
    `MethodDef::any_receiver`: it accepts any receiver, as a Python function does (an
    unbound call without arguments reports the missing `self`). `#[native(class)]`, and the
    names `__init_subclass__` and `__class_getitem__`, make a `classmethod`; `__new__` is a
    `staticmethod` receiving the class; a function without `this` is a `staticmethod` over
    a builtin function; `#[getter] fn x`/`#[setter] fn set_x` make a `property`;
    `#[native(attr)] fn x(rt) -> R` stores its result as the data attribute `x`;
    `#[native(alias = "get")]` binds the same object under another name right after it, and
    a stub `#[native(py = "__rand__", same = "__and__")] fn rand() {}` binds the namespace's
    entry for an earlier member at its own position (`__rand__ = __and__` later in a body);
    `#[native(doc = "...")]` (on the block or a member) is the `__doc__` verbatim, as CPython
    left the docstring (leading and trailing newlines kept), where the doc comment is trimmed
    and then documents only the Rust item. These are the real
    `classmethod`, `staticmethod` and `property` objects with the upstream `__module__`,
    `__qualname__` and `__doc__`.
  - Arguments bind as the Python function of `#[native(signature = "(self, a, b=1, *args,
    c, **kw)")]` binds them (`binding::bind`, CPython's `initialize_locals` rules), with
    Python's messages (`Server.__init__() missing 1 required positional argument: 'value'`,
    `takes from 2 to 3 positional arguments but 4 were given`, `got an unexpected keyword
    argument`, `got multiple values for argument`), built by the same functions as for
    Python functions (`vm::call`). After the receiver, each named parameter is one Rust
    parameter in order; one with a default is an `Option` (`None` when not passed: the body
    applies the upstream default); `*args` is a trailing `&[Value]`, `**kwargs` a last
    `Value` (the dict). Without `signature` the Rust parameter names are the signature, all
    positional-or-keyword. The text, receiver marked `$`, is `__text_signature__`, so
    `inspect.signature` of a bound method matches upstream. (The Clinic binder words errors
    as C functions do and is for natives standing for C functions.)
  - `#[native(leaf)]` or `#[native(leaf(reads, writes))]` on a member declares its body a
    leaf (`MethodDef::as_leaf`, ADR 0223): it runs no Python (no protocol call, no
    conversion: its parameters are `Value`, `Option<Value>` or payloads, or `validate`d),
    inspects no frame and keeps the GIL; `allocates` and `throws` (the binder's) are always
    declared. Traces then call it directly instead of a generic step. A wrong declaration is
    a miscompile. A member without it is declared a leaf that may run Python
    (`SigEffects::CALLBACKS`): traces call its body directly too, but only from an outermost
    frame with every cell published, and with the effects of any Python code.
  - Each member's definition is the constant `Type::PY_<FUNCTION>` (`PY___INIT__` for
    `fn __init__`), what `protocol::Found::is` compares.
- **Protocol calls** (`binding::protocol`): Rust standing for Python source reads
  `self.attr` with `protocol::getattr`, writes with `setattr`, and calls `self.method(...)`
  through `protocol::method`, whose `Found::is(Type::PY_METHOD)` says the lookup found the
  port's own definition unshadowed (run the Rust body directly) and whose `call` runs
  anything else: a subclass's override, a method replaced on the class or assigned on the
  instance, a property, `__getattr__`. `super_method(rt, Type::PY, Type::PY_METHOD, obj,
  &NAME)` is `super().name` as that method sees it. Names are `protocol::Name` statics,
  interned once per interpreter. The lookups go through a per-interpreter table of two-way
  sets keyed by the name and the receiver type's version, holding the interpreter's own
  attribute plans (`objects::attrs::LoadPlan`/`StorePlan`) with their per-hit checks, as
  `js_runtime::node::ic` does for Node's classes. Each `Name` keeps the last load and store
  plan it ran in front of the table (one entry per name and interpreter, no hashing), and a
  dict-entry plan also hits another instance of the class whose `__dict__` holds the name
  itself at the same entry, so fresh objects filled in one order need no new probe.
- **Module globals** (`binding::Global::new("http.client", "_MAXLINE")`): a global the source
  reads at call time, of its own module or another. `get` imports the module on first use and
  reads its dict through a cell holding the entry's index, valid while that entry's key is
  the name itself (any dict, one holding a lazy import's placeholder included), so
  module-attribute assignment and `mock.patch` take effect at the next read; a name that
  moved is looked up again, a placeholder or a name the dict lacks goes to the module's
  attribute protocol.
  A port reads its own module's globals with `get_for(rt, owner)`, passing the native's
  `self`, `cls` or (a module-level native, made with the module as its `self`) its module:
  `OpenClass::create(vm, &PortModule)` records the port module on each class it builds
  (`Type::native_data`), and `protocol::defining_module_named` finds the module of the
  global's name on the nearest recorded class of the owner's MRO (or its type's), so two
  module objects of one name (`import_fresh_module` next to the cached module) each see their
  own globals, as a Python function sees its `__globals__`, and a native of a port class
  that another port module's class derives from reads its own module's globals. `install`
  builds a class of no port module.

## `_x2`: x2-native introspection (ADRs 0031, 0204, 0206, 0207 and 0208)

`crates/builtins/src/stdlib/x2_introspect.rs`, registered as `_x2`:

| Function | Result |
|---|---|
| `dis(x, /, *, file=None, adaptive=False)` | Writes the `x2 --dump=bc` listing of `x` to `file.write` (`sys.stdout` when `None`). `x`: code object, function, bound method (`__func__`), generator/coroutine/async generator (`gi_code`/`cr_code`/`ag_code`), class or module (every `__dict__` member with code, sorted by name, each under `Disassembly of NAME:` and followed by a blank line). Nested code objects follow depth-first. `adaptive=True` appends `  \| EXEC_OPNAME specialised\|disabled\|warming N misses=N respecs=N` to each site-bearing instruction. Anything else: `TypeError: don't know how to disassemble T objects`. |
| `code_info(code)` | dict: `name`, `qualname`, `argcount`, `posonlyargcount`, `kwonlyargcount`, `nlocals`, `framesize`, `flags`, `words`, `slots` (tuple of slot names), `constants` (tuple of their `--dump=bc` texts), `names`, `loops` (tuple of PCs), `exceptions` (list of `(start, end, target, exc_dst)`), `live_tops` (tuple, one per code word). |
| `live_sets(code)` | `{'rows': {pc: (reg, ...)}, 'loops': {pc: (reg, ...)}}`, registers live on entry (codegen.md §1.3.2). |
| `cache_stats()` | `{'enabled': False}`, or under `--cache-stats` also one dict per site kind (`attr`, `global`, `call`, `item`, `iter`) with `specialised`, `failed`, `hits`, `misses`, `despecialised`, `disabled`. |
| `gc_stats()` | the collector's counters: `collections`, `minor`, `major`, `slices`, `promoted`, `objects_allocated`, `bytes_allocated`, `objects_collected`, `bytes_collected`, `live_objects`, `live_bytes`, `peak_committed_bytes`, `max_pause_us`, `total_pause_us`, `pause_histogram` (list). |
| `run_js_worker(channel)` | Runs the `node:worker_threads` worker of `internal:worker` channel `channel` in the calling (sub)interpreter (ADR 0194): `sys.argv` `[file, *argv]`, `node:worker_threads`' worker side, then the file as the main program with its event loop. The exit code (0, `process.exit`'s, 1 for an unhandled error or `terminate()`) and the unhandled error go to the parent; only an unknown channel raises. The worker's thread calls it through `_interpreters.exec`. |
| `interrupt(id, /)` | Raises `KeyboardInterrupt` in the thread running the outermost active `_interpreters.exec`/`call` in subinterpreter `id` at its next poll, JIT traces included, and wakes it from x2's blocking natives (`time.sleep`, locks/`Condition`/`Event`/`queue`/`SimpleQueue`/`Thread.join`, `select`/`poll`/`kqueue`/`epoll`/`selectors`, `socket` I/O, `os.waitpid`/`wait*`/`subprocess`, blocking pipe I/O, and `_interpqueues`/`_interpchannels`) (ADR 0206). Threads started inside the subinterpreter with `threading` are not targeted. Returns `True` if a running thread was signalled, `False` if the interpreter is idle (nothing stays pending for a later `exec`/`call`) or for the main interpreter `0` from a subinterpreter. Raises `_interpreters.InterpreterNotFoundError` for unknown ids (`TypeError`/`OverflowError`/`ValueError` for invalid id values, as `_interpreters`) and `RuntimeError` for the caller's own interpreter. Blocking system calls that only a signal ends are ended with `SIGURG` kicks sent to the target thread while it is armed (ADR 0209): C code between `PyEval_SaveThread` and `PyEval_RestoreThread` (whose `EINTR` loop raises the interrupt from `PyErr_CheckSignals`), `fcntl.flock`/`lockf`/`fcntl`, `os.lockf`, `open`, `_multiprocessing` semaphores, `signal.pause` and `ctypes` calls; `os.system` spawns the shell in its own process group and kills it. x2's kicks never reach Python `SIGURG` handlers. CPU-bound C code and C code that retries `EINTR` without `PyErr_CheckSignals` run until they return. |
| `private_os_state(*, cwd=None, environ=None)` | Installs (or resets) a working directory and environment for the calling subinterpreter without changing the process's cwd or `environ` (ADRs 0207, 0208). Raises `RuntimeError` in the main interpreter. `cwd` is resolved against the interpreter's current directory and must be a searchable directory (defaults to the process cwd); `environ` is a `str -> str` mapping (defaults to a copy of the process environment). Every thread running the interpreter has the directory as its own OS working directory (moved at each GIL take), so relative paths resolve there in `posix`, `open`/`io`, imports (`''` and relative `sys.path` entries), C extensions and the libraries they call, with or without the GIL, and child processes start there (`subprocess`, `os.posix_spawn*`, `os.system`, `os.popen`, `os.exec*` where allowed); paths relative to an explicit `dir_fd` stay relative to that fd. `os.chdir`/`fchdir` change the interpreter's directory only. The environment is the interpreter's C-level `environ`: `os.environ` reflects it immediately, `os.putenv`/`unsetenv` change it, children get it, and C extensions' `getenv`/`setenv`/`unsetenv`/`putenv` (Linux also `secure_getenv`/`clearenv`) use it through import slots rebound after `dlopen` (`os.environ` does not see C-level changes, as in CPython). **Gaps:** direct `environ` reads, environment reads by libraries an extension loads, threads C code starts, and on Linux the `umask` of a thread that ran such an interpreter (its own from then on). |

`code_info` and `live_sets` accept anything `dis` resolves to one code object (`TypeError:
NAME() expected a code object or a function, not 'T'` otherwise).

The stdlib `dis` bindings render ordinary x2 code through `dis_view`; `dis.findlabels`
reads only the canonical word section of x2's NOP-wrapped `co_code` (ADR 0011). The other
payload sections are for verified `types.CodeType` reconstruction, not a CPython decoder.
CPython twins keep CPython bytecode and are passed to those decoders instead (ADR 0181).

### Bytecode assembly and counters (ADR 0204)

The following natives also back JavaScript's `x2:code`. Arguments are positional;
omission, `None`, `null` or `undefined` in an optional position selects its default.
Code arguments accept a code object, function or bound method. PCs are word offsets.

| Function | Result |
|---|---|
| `assemble(text)` | Parse a `--dump=bc` listing, verify it and load a code object. Nested code blocks, literal constants, function specs, cache sites, loops and exception entries use the listing's syntax. Assembling a canonical listing preserves the words, tables and constant values of its code unit. |
| `patch(code, edits)` | Rewrite single instructions in a fresh verified code object. `edits` maps word offsets to instruction text without the PC column; opcodes must be canonical, operands use the existing tables, and each instruction must keep its word length (including `WIDE`). Given a function, also rebind its `__code__`. New execution state starts cold. |
| `function_of(code, globals=None)` | Make a function from code with no free variables; use the caller's globals by default. |
| `site_state(code)` | One adaptive-cache record per site: `pc`, `kind` (`attr`, `global`, `call`, `item`, `iter`, `binary`), `state` (`specialised`, `disabled`, `warming`), `warming` (executions until the next attempt, or `None`), `misses`, `respecs`, `opcode` (current opcode name). |
| `instructions()`, `cycles()` | Running retired instruction and cycle counts, respectively; `None` if unavailable. |
| `counters()` | The counters listed below, `scope` (`"task"`, `"thread"`, or `None`), and `available` (a list of the numeric field names with readings in this snapshot). Unsupported or unreadable fields are present as `None` and omitted from `available`. |
| `measure(fn, n1=200_000, n2=1_200_000, *args)` | First call `fn(n1, *args)` unmeasured, so first-call start-up and compilation happen in the warm-up. Then measure `fn(n1, *args)` and `fn(n2, *args)` natively, without guest wrapper frames. Return `(c2 - c1) / (n2 - n1)` for the instruction counts of those measured calls. The loop's increment and comparison are included; the subtraction removes shared fixed costs. Raises `RuntimeError("no instruction counter")` when unavailable. |
| `measure_by(counter, fn, n1=200_000, n2=1_200_000, *args)` | Like `measure`, including the warm-up, for a numeric `counters()` key. The name can be snake_case or camelCase. An unknown name raises `ValueError`; an unavailable counter raises `RuntimeError` before calling `fn`. |

Parse errors identify the 1-based listing line. Verification checks bytecode invariants,
not the intent of an edit: experimental patches can miscompile or crash (ADR 0203).

Each report has the union of these keys, with the default scope shown by host. Names ending
in `_ns`, `_bytes`, and `_nj` are in nanoseconds, bytes, and nanojoules, respectively.

| Host | Scope | Numeric keys that may be available |
|---|---|---|
| Linux | `thread` | `instructions`, `cycles`, `user_ns`, `system_ns`, `branches`, `branch_misses`, `cache_references`, `cache_misses`, `page_faults`, `context_switches` |
| macOS | `task` | `instructions`, `cycles`, `user_ns`, `system_ns`, `page_ins`, `page_faults`, `context_switches`, `package_idle_wakeups`, `interrupt_wakeups`, `disk_read_bytes`, `disk_write_bytes`, `qos_default_ns`, `qos_maintenance_ns`, `qos_background_ns`, `qos_utility_ns`, `qos_legacy_ns`, `qos_user_initiated_ns`, `qos_user_interactive_ns`, `billed_system_ns`, `serviced_system_ns`, `logical_write_bytes`, `peak_physical_footprint_bytes`, `billed_energy`, `serviced_energy`, `runnable_ns`, `performance_user_ns`, `performance_system_ns`, `performance_instructions`, `performance_cycles`, `energy_nj`, `performance_energy_nj`, `secure_system_ns`, `performance_secure_system_ns`, `peak_neural_footprint_bytes`, `page_wait_ns`, `page_cache_hits` |
| Windows | `task` (except `thread_*`) | `cycles`, `user_ns`, `system_ns`, `thread_cycles`, `thread_user_ns`, `thread_system_ns`, `page_faults`, `peak_resident_bytes`, `peak_commit_bytes`, `peak_paged_pool_bytes`, `peak_nonpaged_pool_bytes` |
| Other | `None` | None |

Linux hardware and software perf counters start on first use on the calling thread;
descendants created after an event opens inherit it. Hardware and page-fault events
exclude kernel mode; the context-switch event includes it and can therefore be denied
when user-mode perf events are allowed. These are raw counts, not scaled for PMU
multiplexing. Unavailable events, including those blocked by `perf_event_paranoid`, have no
fallback count. CPU times are for the calling thread.

The macOS task includes all its threads in both user and kernel mode. PAL uses the newest
`proc_pid_rusage` flavor the host accepts, plus task `getrusage` for faults and switches.
Some optional Mach fields use zero both for an absent kernel provider and for a not-yet
observed count; these are omitted from `available` until a nonzero reading is reported.
Billed and serviced energy use the kernel's accounting units. Windows uses process cycles,
CPU times and lifetime memory peaks, plus explicit calling-thread cycles and times; its
page-fault count is a native 32-bit count and there is no retired-instruction counter.

Counts of different scopes or sources are not equivalent. Choose a measurement tier with
command-line flags or JIT controls: `off(fn)` keeps `fn` out of traces and
`compile_baseline(fn)` puts it in the baseline tier. To measure the interpreter, run with
`--baseline=off` as well as `off(fn)`: a baseline tier compiles a hot loop where it runs,
so `drop_baseline(fn)` lasts only until then.

### `x2:code` (JavaScript)

`lib/ts/x2/code.ts` over `internal:x2` exports `assemble`, `patch`, `functionOf`,
`siteState`, `instructions`, `cycles`, `counters`, `measure` and `measureBy`. The contract above
applies, with camelCase record keys and names in `available`, `null` for `None`, and
JavaScript errors as specified in [jit.md §10.9](jit.md#109-script-side-introspection-adr-0204). The other `_x2`
inspection functions remain available through `py:_x2`.

## `_jit` and `x2:jit` (ADR 0204)

`crates/jit/src/introspect/` registers Python `_jit` and the `internal:jit` namespace
behind JavaScript `lib/ts/x2/jit.ts`. Both imports work with the engine disabled;
`enabled()` and `tiers()` report that state. See [jit.md §10.9](jit.md#109-script-side-introspection-adr-0204)
for the `Trace` class, reports, controls, runtime options, events and IR experiments.

## GIL releases in native modules (ADR 0088, docs/design/threads.md §5)

`crates/builtins/src/stdlib/release.rs` is the only way native modules release the GIL:
`released(rt, f)` (one `Py_BEGIN_ALLOW_THREADS` bracket), `syscall(rt, f)` (PEP 475: `f` returns
`Result<T, errno>`, `EINTR` re-takes the GIL, runs `service_poll` and retries; a handler's
exception propagates), `errno`/`check`/`check_size` (read errno inside the closure),
`HeldBytes` (a `y*` argument for the closure: an exact `bytes` borrowed, other exporters pinned),
`Detached` (non-`Send` interior state for the closure) and `NativeMutex`/`NativeGuard`
(per-object lock taken under the GIL whose
contended wait releases it; `try_lock`, `lock`, `lock_until`, `held_here`, `unlocked`). Closures
touch no `Value`, heap object, `Rt` or payload cell. The calling thread resumes its own stable
block (ADR 0173); callers re-read shared object state afterwards and
release every `PinnedView`/`HeldBytes` on every path. Which calls release is catalogued in
docs/design/threads.md §5.5; codec, hash and buffered/text stream objects hold a `NativeMutex`
(§5.4): a second thread waits, the same thread re-entering a buffered stream raises
`RuntimeError("reentrant call inside <...>")`.

## Leaf accelerators and `-X x2_leaves=off` (ADR 0214)

A *leaf* is a private native module `_x2_<module>` behind a library module x2 owns in `lib/`
(docs/roadmap/stdlib-in-rust.md, "Rules"). The owned module imports it inside
`try`/`except ImportError` and binds its names to `None` when that fails, as `lib/re/__init__.py`
does with `_x2_re`; each leaf function returns the complete answer of the public Python
function or declines having changed nothing, and the function then runs its original code.
`crates/builtins/src/stdlib.rs` registers leaves with `register_leaf`, not `register_native`.

`-X x2_leaves=off` (or `X2_LEAVES=off`; the option wins, `-E`/`-I` ignore the variable, any
value but `on`/`off` is a fatal start-up error) leaves every leaf out of the native-module
table of the interpreter and of its subinterpreters: importing one raises
`ModuleNotFoundError`, it is missing from `sys.builtin_module_names`, and every owned module
runs its Python reference code. The option appears in `sys._xoptions` like any `-X` option.
Natives that other code needs unconditionally (`_x2` introspection, `_x2_sqlite3` behind
`bun:sqlite`) are not leaves and stay. A program prints the same either way; the corpus
(`cargo x corpus`, a second pass over the cases of owned modules) and
`cargo x cpython-suite --modes=default,interp,noleaves` check both ways.

## Native library modules and `-X native_stdlib` (ADR 0217)

A *port* builds a Python module of the pinned standard library in Rust
(docs/roadmap/stdlib-in-rust.md, "What a port is"). It is a `vm::import::LibraryPort` next to
its Rust under `crates/builtins/src/stdlib/`, entered by `stdlib::register` with
`vm::import::register_port`:

- `name`: the dotted module name; `doc`: the upstream docstring (`__doc__`, left `None` under
  `-OO`); `imports`: `(attribute, module)` for each module the upstream source binds only for
  its implementation (`(attribute, "module:name")` for a name it imports from a module);
  `natives`: the native modules the source imports with a pure-Python fallback
  (`try: from _stat import * except ImportError: ...`): while `sys.modules` maps one to `None`
  (`import_fresh_module(..., blocked=[...])`) the source runs instead of the port;
  `exec(vm, &PortModule)`: fills the module in upstream order.
- The import system finds and creates the module exactly as for the source file (spec with
  `origin`, `cached` and the source loader, `__file__`, `__path__` of a package, the module in
  `sys.modules` while `exec` runs). The source loader's `exec_module` runs the port when the
  file is the pinned library's (or x2's own one, ADR 0165) and the switch allows it. The module
  is not in `sys.builtin_module_names`.
- `importlib.reload` and `exec_module` on a fresh module of the same spec run the port again on
  that module object; names it does not set survive a reload. `get_code` compiles the file, so
  `runpy`, `python -m`, `inspect.getsource(module)` and a spec for the file under another
  name see the upstream source.
- With `imports`, the module's dict holds a native `__getattr__` (imports and binds an
  implementation import on its first read; other names raise the module's ordinary
  `AttributeError`) and `__dir__` (the namespace without the two hooks, plus the unread
  imports). Names upstream re-exports from another module are real attributes, set by `exec`.
- Precompiled members: `crates/builtins/src/stdlib/<dir>/members.py` begins with
  `# port: <module>` and holds only `def`, `async def`, `class`, `import` (lazy included)
  and `if` statements whose branches hold only those (upstream's conditional definitions,
  their conditions evaluated against the port's globals; `if True:` keeps a member's upstream
  indentation); `# line N` places what follows
  at line `N` (forward only) so code carries the upstream line numbers. The build
  script prepares, compiles and verifies each file and embeds it as the `Members` static
  `port::members::<DIR>` (directory name in capitals; a nested directory joins its path with
  `_`: `multiprocessing/pool/members.py` is `MULTIPROCESSING_POOL`).
  `port::members::instantiate(vm, module,
  &STATIC)` runs the unit with the module's dict as globals and locals, every code object named
  like the module's file (`PortModule::filename`), so functions have `__globals__` of the
  module, their upstream `co_firstlineno`, and their lines in tracebacks and
  `inspect.getsource`. Under `-O`/`-OO` the text is compiled at that level instead.

`-X native_stdlib=off` (or `X2_NATIVE_STDLIB=off`) runs every module from its source; a
comma-separated list of module names (`-X native_stdlib=json,http.client`) runs those from
source; `on` is the default. The option wins over the variable, `-E`/`-I` ignore the variable,
and any other value is a fatal start-up error. It is applied per interpreter by
`program::configure` (subinterpreters inherit it). A process started with `X2_STDLIB` set, or
whose library directory is not the pin or a copy carrying the build's bootstrap digest
(ADR 0176), runs no port at all; this is decided once per process. A program prints the same
with ports on and off.

### `enum` (the first port)

`crates/builtins/src/stdlib/enum_.rs` (+ `enum_/{basic,dict,meta,enums,flag,simple,support}.rs`
and `enum_/members.py`) builds `enum` in `enum.py`'s order. `nonmember`, `member`, the
`_not_given`/`_auto_null` sentinels, `auto`, `enum.property`, `_proto_member`, `EnumDict`,
`EnumType`, `Enum`, `ReprEnum`, `IntEnum`, `StrEnum`, `FlagBoundary`, `Flag` and `IntFlag`
are `#[native(py, open)]` classes; the enumerations among them are made by `EnumType` itself
(`__prepare__` returns an `EnumDict`, `_proto_member.__set_name__` makes each member while
`type.__new__` runs), so user class bodies run every hook in the source's order. `Flag` and
`IntFlag` get their `boundary=` as `_boundary_` right after creation (same value, same
namespace position). `_simple_enum` is native; `EnumCheck` is made by it from the members
file's class. The natives read `enum`'s globals at call time from the module their receiver
belongs to (`port::global`, below), so an `enum` imported anew next to the cached one keeps
its own globals; data attributes computed while a class is made read the module being built
(`port::building`). `Flag._generate_next_value_` (a staticmethod, with no receiver) uses a
Rust copy of `_high_bit`; `auto()`'s and `EnumType.__call__`'s defaults (`_auto_null`,
`_not_given`) are read from the module when called.

Python in `members.py`, with the source's line numbers: `EnumType.__iter__`,
`__reversed__`, `_create_`, `_convert_` and `__signature__`; `Flag.__iter__`,
`_iter_member_by_value_` (also `_iter_member_`) and `_iter_member_by_def_`;
`pickle_by_global_name` (also `_reduce_ex_by_global_name`), `pickle_by_enum_name`,
`global_enum`, `global_enum_repr`, `global_flag_repr`, `global_str`, `_dataclass_repr`,
`unique`, `verify`, `bin`, `show_flag_values`, `_iter_bits_lsb`, `_high_bit`,
`_make_class_unpicklable`, `_test_simple_enum`, `_old_convert_` and the module's private
predicates (`_is_dunder`, `_is_sunder`, `_is_private`, `_is_descriptor`,
`_is_internal_class`, `_is_single_bit`). The natives use Rust copies of those predicates:
rebinding them in the module does not change `EnumDict` or `_simple_enum`.

Visible differences, as the plan accepts: the Rust methods are builtins (`Enum.name.fget`,
`Flag.__or__`, `EnumType.__call__`, ...); a namespace entry the source holds as a plain
function and a port holds as a `staticmethod` around a builtin (`__new__`,
`_generate_next_value_`, the saved `__new_member__`) reads the same through the class.
`tests/stdlib_enum_port.rs` compares one report of surface and behavior with and without
the port.

### `types`, `abc`, `_collections_abc`

Every start imports `abc` and `_collections_abc` (through `os`), and `enum` imports `types`;
the three are ports.

- `crates/builtins/src/stdlib/types_.rs` binds what `_types` exports (`from _types import
  *`), then the members file `types_/members.py` (`new_class`, `resolve_bases`,
  `prepare_class`, `_calculate_meta`, `get_original_bases`, `DynamicClassAttribute`,
  `_GeneratorWrapper`, `coroutine`, all Python), then `__all__` as the source computes it.
- `crates/builtins/src/stdlib/abc_.rs`: `ABCMeta` (bases `type`) and `ABC` (`__slots__ =
  ()`) are `#[native(py, open)]` classes; `ABCMeta.__new__` is a native calling the
  module's `_abc_init` global at call time, as the source does. Python in
  `abc_/members.py`: `abstractmethod`, `abstractclassmethod`, `abstractstaticmethod`,
  `abstractproperty`, `update_abstractmethods` and `ABCMeta`'s other methods (from a holder
  class): `register`, `__instancecheck__` and `__subclasscheck__` stay frames of `abc`,
  because code that inspects its caller's module depends on them (`typing` allows protocol
  subclass checks only from `abc` and `functools`), and `_dump_registry`,
  `_abc_registry_clear`, `_abc_caches_clear`.
- `crates/builtins/src/stdlib/collections_abc.rs` runs the module-level statements in Rust:
  the imports, `GenericAlias`/`EllipsisType`/`FunctionType`, `__all__`, `__name__ =
  "collections.abc"` before any class is made, the private iterator and view type names
  (found as the source finds them, by calling `iter()`/`type()` on empty objects),
  `framelocalsproxy`, the registrations of the builtin types and the move of `ByteString`
  behind `__getattr__`. Every ABC and its mixins stay Python in
  `collections_abc/members.py` (made by the Rust `ABCMeta`). The registrations run after the
  classes, in the source's order; registries and the cache token end as the source leaves
  them.

`port::global(rt, owner, "enum", &NAME)` is how a port's natives read their module's
globals: the module of that name `owner` (the native's `self`, `cls`, or the module for a
module-level native) belongs to, through `protocol::defining_module_named` (the "Module
globals" item above). `port::building`
wraps a port's `exec` so that code run while its classes are made (data attributes) reads
the module being built (`building_global`). `port` also has the helpers the ports share
for module-level statements: `reserve`, `reorder` (moves the names a port bound out of
source order to the end in order, each entry in place: a value held only in Rust heap memory
while the table rebuilds is freed, gc.md G1), `bind`, `star` for `from m import *`,
`str_list`, `builtin`, `resolve`. Visible
differences, as the plan accepts: `ABCMeta.__new__` is a builtin.
`tests/stdlib_abc_types_port.rs` compares one report of the three modules with and without
the ports.

### `stat`, `genericpath`, `posixpath`, `os`

Every start imports these four (`site` imports `os`).

- `stat_.rs`: the source's definitions are all replaced by `_stat`'s (`from _stat import *`)
  except `SF_RESTRICTED`, the `FILE_ATTRIBUTE_*` constants and `_filemode_table`; the port
  binds those and `_stat`'s names at the source's positions. No Python runs.
- `genericpath_.rs`: imports and `__all__` in Rust; every function and the `ALL_BUT_LAST` /
  `ALLOW_MISSING` singletons from `genericpath_/members.py`.
- `posixpath_.rs`: constants, imports, `from genericpath import *`, `__all__`,
  `splitext.__doc__`, `_varpattern`/`_varsub`/`_varsubb` and `supports_unicode_filenames` in
  Rust; `splitroot` and `normpath` are `posix._path_splitroot_ex` and `posix._path_normpath`
  (x2's `posix` always has them; the source's fallback definitions are not ported); the
  other functions from `posixpath_/members.py`.
- `os_.rs`: imports, `from posix import *` and `_exit`/`_clearenv`/`_create_environ`,
  `os.path` and `sys.modules['os.path']`, the `supports_*` sets (the source's `_add` steps in
  order over `posix._have_functions`), `SEEK_*`, every `__all__` addition, `environ` (made by
  the source's `_create_environ_mapping` over `posix.environ`), `environb`, `fsencode` /
  `fsdecode` (from `_fscodec`), the `P_*` constants, the `fspath` fallback and the
  `process_cpu_count` alias run in Rust. Every function and class is in `os_/members.py`,
  the conditional ones under the source's own `if` statements (`fwalk`, `spawn*`, `popen`,
  `_wrap_close`, the Windows names, `process_cpu_count`). Names are reserved in source order,
  conditional ones only when their condition holds. Without `posix` the port raises the
  source's `ImportError('no os specific module found')` (x2 has no `nt`).

`tests/stdlib_os_port.rs` compares one report of the four modules with and without the
ports; the port tests share `tests/support/port_report.rs`.

### `functools`, `collections`, `operator`, `keyword`, `reprlib`

- `functools_.rs`: the source's imports and the functions and classes it keeps are
  `functools_/members.py`; `__all__`, `WRAPPER_*`, `_initial_missing`, `_NOT_FOUND`,
  `_convert` and `_CacheInfo` (made by `namedtuple` with `module='functools'`, the module
  the source's call finds from its frame) are bound in Rust, and so are `_functools`'s
  `cmp_to_key`, `partial`, `Placeholder`, `_PlaceholderType`, `_lru_cache_wrapper` and
  `reduce`.
- `collections_.rs`: the source's imports (the lazy `copy` and `heapq` ones stay lazy: they
  run in the members' module frame) and the classes and `namedtuple` are
  `collections_/members.py`; `__all__`, `sys.modules['collections.abc']`, `abc` and
  `_collections`'s `deque` (registered as a `MutableSequence`), `_deque_iterator`,
  `defaultdict`, `OrderedDict`, `_tuplegetter`, `_count_elements` are bound in Rust.
- `operator_.rs`: `__all__`, `_abs`, `_operator`'s names and `__doc__`, and the dunder
  aliases; no Python runs. `keyword_.rs`: the two lists and their `frozenset.__contains__`
  predicates. `reprlib_.rs`: imports, `recursive_repr`, `Repr` and `_possibly_sorted` from
  `reprlib_/members.py`; `aRepr` and `repr` bound in Rust.

The sources define Python versions of what their native modules then replace (`partial`,
`reduce`, `OrderedDict`, every `operator` function, ...); the ports do not make them, and
the names keep the source's namespace positions. `tests/stdlib_functools_collections_port.rs`
compares one report of the five modules with and without the ports.
Ports (roadmap "P3 — Ports"):

- `threading` (`stdlib/threading.rs`, members `stdlib/threading/members.py`): every function
  and class is the upstream source, precompiled. `Condition`, `Semaphore`, `BoundedSemaphore`
  and `Event` were Rust classes; traced as Python (`with` blocks, the lock family's trace
  bodies and bound lock methods inlined) they run faster, so they stay Python. The module
  body's statements (the `_thread` aliases, `_active`, `_limbo`, `_dangling`, `_main_thread`,
  the `os.register_at_fork` handler) run in `exec` in upstream order, and the namespace keeps
  the source's order.
- `queue` (`stdlib/queue/port.rs`, members `stdlib/queue/members.py`): `Empty` (fallback),
  `Full`, `ShutDown`, `Queue`, `PriorityQueue`, `LifoQueue` and `_PySimpleQueue` precompiled
  (the queues for the same reason as `threading`'s classes). `deque`, `heappush` and
  `heappop` are the objects of `_collections` and `_heapq`.
- `multiprocessing.pool` (`stdlib/multiprocessing/pool.rs`, members
  `stdlib/multiprocessing/pool/members.py`): `ExceptionWithTraceback` is a Rust open class
  reading `traceback` through the module, which binds it as an implementation import on first
  read (a task that raised); every other member is upstream, precompiled, and the module-level
  imports and constants are set by `exec`. Importing the pool (as `Pool()` does) loads no
  `traceback`.
- `multiprocessing.util` (`stdlib/multiprocessing/util.rs`, members
  `stdlib/multiprocessing/util/members.py`): every function and class is upstream,
  precompiled; `exec` binds the module body's values (constants, the after-fork and finalizer
  registries, `MAXFD`) before them, since definitions read some as defaults, and registers
  `_exit_function` with `atexit`. `_args_from_interpreter_flags` is an implementation import of
  `subprocess._args_from_interpreter_flags` (read through the module by `spawn` and
  `resource_tracker`), so importing the pool loads no `subprocess`.
- `multiprocessing.popen_fork` (`stdlib/multiprocessing/popen_fork.rs`): `Popen` is a Rust open
  class following upstream over `returncode`, `finalizer`, `pid` and `sentinel`, reading `os`,
  `signal`, `atexit` and `util` as module globals at call time. `_launch` sets
  `resource_tracker._fork_intent.preserve_fd` around the fork only when that module is in
  `sys.modules` (its at-fork handler, the flag's one reader, exists only then), so a forked
  process imports no resource tracker, `spawn`, `runpy`, `json` or `base64`.
- `_weakrefset` (`stdlib/weakrefset.rs`, members `stdlib/weakrefset/members.py`): `WeakSet`
  is the upstream class, precompiled; `ref` is `_weakref.ref` and `GenericAlias` the native
  type `types` re-exports, so neither it nor `threading` (`_dangling = WeakSet()`) imports
  `types` (`queue` does: `_PySimpleQueue`'s class body reads `types.GenericAlias`).
- `asyncio` (`stdlib/asyncio_.rs` and `stdlib/asyncio_/`, one port per submodule, members in
  `stdlib/asyncio_/<module>/members.py`), roadmap 3.19. `asyncio.events`: `Handle`,
  `_ThreadSafeHandle` and `TimerHandle` (upstream `__slots__`), `AbstractServer`,
  `AbstractEventLoop`, the policies, `_RunningLoop` and the module functions are Rust;
  `get_event_loop_policy`/`set_event_loop_policy` (their `warnings._deprecated` counts the
  Python frame) and every coroutine method are precompiled, the classes take the latter from
  the members' holder classes. `asyncio.base_events`: `BaseEventLoop`'s loop core
  (`call_soon`, `call_later`, `call_at`, `call_soon_threadsafe`, `_run_once`, `run_forever`,
  `run_until_complete`, `stop`, `close`, the task factory, the async-generator hooks, the
  handler and debug accessors), `_format_handle`, `_format_pipe` and
  `_run_until_complete_cb` are Rust over upstream's attributes (`_ready` a `deque`,
  `_scheduled` a `heapq` list); the coroutine methods, `__del__`, `_do_shutdown`,
  `default_exception_handler`, `call_exception_handler`, `Server`,
  `_SendfileFallbackProtocol` and the address helpers are precompiled. `asyncio.runners`:
  `Runner` (but `Runner.run`, which defines a coroutine function), `run` and
  `_cancel_all_tasks` are Rust, `_State` precompiled. `asyncio.selector_events`:
  `BaseSelectorEventLoop`'s constructor, self-pipe, selector registration (`_add_reader`,
  `_remove_reader`, `_add_writer`, `_remove_writer`, `add_*`, `remove_*`), `_process_events`,
  `_ensure_fd_no_transport`, `close` and transport factories are Rust; the `sock_*`
  coroutines with their callbacks, the server side, `_make_ssl_transport`,
  `_test_selector_event` and the transport classes are precompiled. `asyncio.unix_events`:
  `_UnixSelectorEventLoop`'s constructor, `close`, signal dispatch (`_process_self_data`,
  `_handle_signal`, `_check_signal`), pipe transport factories and
  `_child_watcher_callback`, and `_UnixDefaultEventLoopPolicy` are Rust;
  `add_signal_handler`, `remove_signal_handler`, the coroutines, `_stop_serving`, the module
  functions and the transport and child-watcher classes are precompiled. `asyncio.mixins`:
  `_LoopBoundMixin` is Rust. `asyncio.locks`: `Lock`, `Event`, `Condition`, `Semaphore` and
  `BoundedSemaphore` are Rust but their coroutine methods (`acquire`, `wait`, `wait_for`);
  `_ContextManagerMixin`, `_BarrierState` and `Barrier` are precompiled. `asyncio.queues`:
  `Queue`, `PriorityQueue` and `LifoQueue` are Rust, `_init`, `_get`, `_put`, `full`, `empty`
  and `qsize` called through the protocol; `put`, `get`, `join`, `PriorityQueue._put`/`_get`
  (defaults capture `heapq`'s functions) and the exceptions are precompiled.
  `asyncio.taskgroups`: `TaskGroup` is Rust but `__aenter__`, `__aexit__`, `_aexit` and the
  annotated `_is_base_error`. `asyncio.timeouts` runs its body in Rust; `_State`, `Timeout`,
  `timeout` and `timeout_at` (annotated signatures) are precompiled. `asyncio.log`,
  `asyncio.constants`, `asyncio.exceptions`, `asyncio.base_futures` (`isfuture`),
  `asyncio.coroutines` (`iscoroutine`), `asyncio.futures` (`_get_loop`,
  `_set_result_unless_cancelled`), `asyncio.tasks` (`create_task`, `_release_waiter`,
  `ensure_future`, `_discard_awaited_by`, `gather` with a native `_GatherCallback` callable)
  and the `asyncio` package `__init__` (`__getattr__` precompiled) run their module bodies in
  Rust, with direct fast paths into `_asyncio` for exact native `Future`/`Task` instances and
  unoverridden `BaseEventLoop.create_task`/`create_future`/`get_debug`. Every
  `self.method()` and module global of the source goes through the protocol, so subclasses,
  patched globals and a fresh `asyncio` next to the cached one behave as the source; a
  handle's debug
  `_source_traceback` starts at the innermost Python frame (the natives have none to drop).
  `_asyncio` schedules callbacks through the port's `call_soon` without a call when the loop's
  `call_soon` is it. `tests/stdlib_asyncio_port.rs` compares a report with and without the
  ports; `corpus/tools/cpython_suite.py --modes noports` runs `test_asyncio` from source.

### `shutil`

`crates/builtins/src/stdlib/shutil_.rs` runs the module body; every function and class is the
source's, in `shutil_/members.py`, with the source's `if` statements choosing `_copyxattr`
and `_rmtree_islink` and an `if True:` keeping `disk_usage` at its upstream indentation. The
source imports `zlib`, `bz2`, `lzma` and `compression.zstd` only to set `_ZLIB_SUPPORTED`,
`_BZ2_SUPPORTED`, `_LZMA_SUPPORTED` and `_ZSTD_SUPPORTED` and deletes them again: the port
sets each flag to whether that import would succeed (already imported, blocked with `None` in
`sys.modules`, or the interpreter's native `zlib`/`_bz2`/`_lzma`/`_zstd`) and loads none of
them, so they are absent from `sys.modules` after `import shutil`. The format tables,
`_use_fd_functions`, `_rmtree_impl` and `_ntuple_diskusage` are built in the source's order.
`tests/stdlib_shutil_port.rs` compares one report with and without the port.

### `tempfile`

`crates/builtins/src/stdlib/tempfile_.rs` runs the module body; every function and class but
`_RandomNameSequence` is the source's, in `tempfile_/members.py` (an `if True:` keeps the
POSIX `TemporaryFile` at its upstream indentation; where the source binds `TemporaryFile =
NamedTemporaryFile` instead, the port does too). `_RandomNameSequence` is a Rust class with
the source's namespace, docstring and `__static_attributes__`; its `rng` property is the only
reader of `_Random`, which is an implementation import (`("_Random", "random:Random")`): `import
tempfile` does not load `random` until the first temporary name is drawn, or `_Random` is
read. Replacing `tempfile._Random` changes the generator as with the source.
`tests/stdlib_tempfile_port.rs` compares one report with and without the port.

### `subprocess`

`crates/builtins/src/stdlib/subprocess_.rs` runs the module body, the capability probes
(`_can_use_pidfd_open()`, `_can_use_kqueue()`, `_use_posix_spawn()`) included; every function
and class but `_text_encoding` is the source's, in `subprocess_/members.py` (`if True:` keeps
the POSIX `_del_safe`, `_communicate_io_posix` and `_cleanup` at their upstream indentation;
the source's `if _can_fork_exec:` chooses `_del_safe`). `_text_encoding` is Rust and the only
reader of `locale`, an implementation import: `import subprocess` does not load `locale` until
a text-mode `Popen` without an encoding asks for the locale's. Its `EncodingWarning` (under
`-X warn_default_encoding`) goes to the same frame as the source's. x2 has no Windows branch:
where the source would take it (an importable `msvcrt`), the port raises the source's
`import _winapi` failure. `tests/stdlib_subprocess_port.rs` compares one report with and
without the port.

### `selectors`

`crates/builtins/src/stdlib/selectors_.rs` runs the module body: the imports, the event
constants, `SelectorKey` (`collections.namedtuple` with `module='selectors'`, the value the
source's call finds from its frame) and its docs, the epoll masks and `DefaultSelector`
through the source's `_can_use`. Every function and class is the source's, in
`selectors_/members.py`, where the source's `if hasattr(select, ...)` statements decide which
selector classes exist. `tests/stdlib_selectors_port.rs` compares one report with and
without the port.

### `html`, `html.entities`

- `html_entities.rs`: no Python runs. The source's dict displays are the static tables of
  `html_entities/tables.rs`, generated from the pinned module by `html_entities/generate.py`
  (rerun it with `python3.15` when the pin moves); `name2codepoint` and `html5` are built
  from them in the displays' order, then `codepoint2name` and `entitydefs` by the source's
  loop, sharing its name strings. The source's loop variables are not left behind, as its
  `del` leaves none.
- `html_.rs`: `escape`, `_replace_charref` and `unescape` are `html_/members.py`; `_re`,
  `_html5` (importing `html.entities`, which binds `entities` on the package first),
  `__all__`, `_invalid_charrefs`, `_invalid_codepoints` (inserted in the display's order)
  and `_charref` are made in Rust.

`tests/stdlib_html_port.rs` compares one report of both modules with and without the ports.

### `http.client`, `http.server`, `socketserver`, `urllib.request` (ADR 0228)

- The four modules' imports, functions and classes are their members files
  (`http_client/`, `http_server/`, `socketserver_/`, `urllib_request/members.py`); the
  module-level statements run in Rust in the source's order. Imports used only inside
  functions are `lazy import`s: `ssl` in `http.client` and `urllib.request` (OpenSSL is not
  loaded for plain HTTP), `html`, `mimetypes`, `shutil` and `datetime` in `http.server`,
  `base64`, `contextlib`, `hashlib`, `string` and `tempfile` in `urllib.request`.
  `vars(module)` shows their placeholders until first use.
- `HTTPSConnection` and `urllib.request.HTTPSHandler` exist (and are in `__all__`) when a
  finder on `sys.meta_path` has a spec for `_ssl` (or it is imported), the condition
  `_have_ssl` reports; the source's condition was that `import ssl` succeeds.
- Natives installed in the members' classes (ADR 0228), where they measured faster than the
  compiled source: `http.client.parse_headers` (a module function);
  `HTTPConnection._send_output`, `send`, `_output`, `putrequest`, `_encode_request`,
  `_validate_method`, `_validate_path`, `_validate_host`, `putheader`, `endheaders`;
  `BaseHTTPRequestHandler.parse_request`, `handle_one_request`, `handle`, `send_response`,
  `send_response_only`, `send_header`, `end_headers`, `flush_headers`,
  `_colorize_request`, `log_request`, `log_message`, `version_string`, `date_time_string`,
  `log_date_time_string`, `address_string`. `HTTPResponse` and `socketserver` keep their
  source's methods. The source's function runs for `parse_request` lines other than
  `METHOD SP PATH SP HTTP/1.x`, for a `send` or `_send_output` body other than `None` or an
  exact `bytes`, and for `parse_headers` whenever `_read_headers`, `_parse_header_lines`,
  `email.parser.Parser` or the default message class were replaced.
- `parse_headers` reads a plain Compat32 block (printable ASCII names, values without CR,
  no continuation lines, no `message/` or `multipart/` content type) into the message's raw
  `_headers` with an empty payload, from an exact `BufferedReader`'s read-ahead when the
  whole block is there, else line by line through `readline`, with the source's limits and
  errors; any other block goes to `_parse_header_lines`.
- `urllib.request.urlopen` builds the shared default opener under `_opener_lock` (made once
  per module, re-initialized in a forked child), so concurrent first calls make one opener.
- The modules replace x2's owned copies (`lib/http/`, `lib/email/parser.py`,
  `lib/urllib/request.py`) and the `_x2_http` leaf.

`tests/stdlib_http_port.rs` compares one report of the four modules with and without the
ports.

### `encodings.aliases`

`crates/builtins/src/stdlib/encodings_aliases.rs` builds the module's one global, `aliases`,
from a static table of the source's 396 entries in the source's order (the 101 codec names
are one string each, as the source's constants are). `codecs.lookup` of a codec not yet loaded
imports the module; the port skips loading the compiled dict literal and running it.
`tests/stdlib_encodings_aliases_port.rs` compares the module with and without the port.

### `io`, `site`, `copyreg`, `weakref`, `contextlib`

- `io_.rs`: the streams stay `_io`'s; the source's imports, `IOBase`, `RawIOBase`,
  `BufferedIOBase`, `TextIOBase` and the `Reader`/`Writer` protocols are `io_/members.py`;
  `__author__`, `__all__`, `SEEK_*`, `GenericAlias` and the registrations of `_io`'s classes
  (and `_WindowsConsoleIO`'s, when `_io` has it) run in Rust.
- `site_.rs`: the imports (lazy ones stay lazy), every function and `StartupState` are
  `site_/members.py`; `PREFIXES`, `ENABLE_USER_SITE`, `USER_SITE`, `USER_BASE` and the
  module-level `main()` (unless `-S`) and `_script()` (as `__main__`) calls run in Rust.
  `main()` and its steps are the source's Python, so `sys.path`, `.pth`/`.start` handling,
  venv detection and the `sitecustomize`/`usercustomize` imports are unchanged; the start-up
  heap image reads `getsitepackages()` and `USER_SITE` from the module after it runs.
- `copyreg_.rs`: functions from `copyreg_/members.py`; the tables, `_HEAPTYPE`, `_new_type`
  and the three `pickle(...)` registrations (through the module's `pickle`) in Rust.
- `weakref_.rs`: imports and classes from `weakref_/members.py`; `ProxyTypes`, `__all__` and
  `MutableSet.register(WeakSet)` in Rust.
- `contextlib_.rs`: imports (the lazy `inspect` one stays lazy), classes and functions from
  `contextlib_/members.py`; `__all__` and `_sentinel` in Rust.

`tests/stdlib_io_site_port.rs` compares one report of the five modules with and without the
ports.

## `_socket` and `select` (ADR 0032)

`crates/builtins/src/stdlib/socket.rs` (+ `socket/{address,constants,message,object,resolver}.rs`),
registered as `_socket`; `crates/builtins/src/stdlib/select.rs` (+ `select/{poll,kqueue,epoll}.rs`),
registered as `select`. They serve CPython's unchanged `socket.py`, `selectors.py`,
`socketserver`, `asyncio` and `logging.handlers`.

- `_socket.socket` (`TypeKey` `_socket.socket`) is a subclassable native type holding the
  descriptor, family, type (Linux: without `SOCK_NONBLOCK`/`SOCK_CLOEXEC`), protocol and a
  timeout in nanoseconds (`-1` blocking, `0` non-blocking, positive: wait with `poll(2)` before
  each attempt). New descriptors are close-on-exec. `__del__` emits
  `ResourceWarning: unclosed <repr>` with the socket as source, then closes; payload `Drop`
  closes a descriptor no finalizer closed.
- A receive (`recv`, `recvfrom`, `recv_into`, `recvfrom_into`) or a `sendall` chunk on a socket
  that would wait (blocking or timeout mode) and without `MSG_PEEK`/`MSG_WAITALL` is first tried
  once with `MSG_DONTWAIT` while the GIL is held (`call_quick`, ADR 0211): its result or error
  is the call's; only "would block" goes on to the released path below. A single `send`,
  `sendto`, `sendmsg`, `accept` and `connect` always take the released path, and so do
  `sendall` chunks on macOS, whose `send` can wait despite `MSG_DONTWAIT`.
- Every blocking call (the readiness `poll` and each attempt) runs with the GIL released
  (`stdlib/release.rs`, docs/design/threads.md §5) and retries `EINTR` after
  `VmThread::service_poll` (signal handlers may raise), recomputing the remaining timeout and
  re-reading the descriptor and timeout from the socket; timeouts raise `TimeoutError('timed out')`,
  `connect_ex` returns `EWOULDBLOCK` instead. Errors are errno-mapped `OSError` subclasses;
  resolver failures raise `socket.gaierror(code, gai_strerror)` / `socket.herror`.
- Audit events: `socket.__new__`, `socket.bind`, `socket.connect` (also `connect_ex`),
  `socket.sendto`, `socket.sendmsg`, `socket.getaddrinfo`, `socket.gethostbyname` (also
  `gethostbyname_ex`), `socket.gethostbyaddr`, `socket.gethostname`, `socket.sethostname`,
  `socket.getnameinfo`, `socket.getservbyname`, `socket.getservbyport`.
- `select.select` uses `select(2)` (`FD_SETSIZE` limit; a zero timeout keeps the GIL, as `poll(0)` does, ADR 0211); `select.poll()` objects keep
  registrations in insertion order; `kqueue`/`kevent` exist on macOS, `epoll` on Linux.
  `select.error is OSError`.
- Buffers are pinned once per call (`PinnedView`, so a `bytearray` cannot resize while the GIL
  is released); `sendmsg`/`recvmsg_into` data is copied (ADR 0032 and its addendum).

## `binascii`, `zlib`, `array` (native, safe Rust)

- `stdlib/clinic.rs` binds mixed positional-only / keyword / keyword-only signatures with
  Argument Clinic's messages (`Signature` + `clinic::bind`), plus the `bool`, `int`,
  `Py_ssize_t` and bitwise `unsigned int` (`I`) converters; new native modules use it.
- `binascii` (`stdlib/binascii.rs`): every 3.15 function with CPython's acceptance rules
  (strict and lenient base64, base32, Ascii85/base85/Z85, uuencode, quoted-printable, hex
  with `sep`/`bytes_per_sep`),
  `crc32` and `crc_hqx`; `Error` (`ValueError`) and `Incomplete`
  (`Exception`) are heap classes with `__module__ == 'binascii'`. `a2b_*` accept ASCII `str`.
- `zlib` (`stdlib/zlib.rs`, ADR 0086): a port of CPython 3.15.2's `zlibmodule.c` over the
  system libz: `compress`/`decompress`, `compressobj`/`decompressobj` (every `wbits` form, `zdict`,
  flush modes), `Compress`/`Decompress` (`copy`, `__copy__`, `__deepcopy__`, `unused_data`,
  `unconsumed_tail`, `eof`), `_ZlibDecompressor`, `crc32`/`adler32` and their `_combine`
  forms, constants; output is libz's (byte-identical to CPython on the same libz) and
  `ZLIB_VERSION == ZLIB_RUNTIME_VERSION == zlibVersion()`.
- `array` (`stdlib/array.rs`): `array.array` (base type, subclassable) over native-endian
  storage shared through `Rc`; buffer export (`u` exports format `w`) pins the storage with an
  `ExportCounter`, and every resizing operation raises `BufferError: cannot resize an array
  that is exporting buffers` while a view is live. Pickling uses `_array_reconstructor` with
  CPython's machine format codes from protocol 3.

## `_posixsubprocess`, `pwd`, `grp`, `resource`, `fcntl`, `termios`

`crates/builtins/src/stdlib/{posixsubprocess,pwd,grp,resource,fcntl,termios}.rs`, each registered
under its CPython name. Positional-only signatures bind through `stdlib/clinic.rs`; descriptors
convert like `PyObject_AsFileDescriptor` (`fcntl::file_descriptor`, shared with `termios`);
uids and gids like `_Py_Uid_Converter`/`_Py_Gid_Converter`
(`posixsubprocess::id_converter`/`id_value`, shared with `pwd`/`grp`).

- `_posixsubprocess.fork_exec` takes CPython 3.14's 22 positional arguments and checks them in
  CPython's order. Everything the child needs (argv, executable list, environment, cwd, kept
  descriptors, groups) is converted before launch. On macOS ordinary children use `posix_spawn`
  file actions; credential changes, umask, overlapping stdio remaps, and `preexec_fn` use fork.
  On spawn failure fork reports the precise setup/exec error through the standard pipe.
  `node:child_process` uses the same launcher via `_node_spawn`, which can instead return the
  negative spawn errno on macOS: Node needs no waitable pid or `noexec:chdir` detail on failure.
  On the fork path, without `preexec_fn` the child makes only
  async-signal-safe calls on that data. With `preexec_fn`, the `os.register_at_fork` callbacks run
  around the fork (`before`, `after_in_child`, `after_in_parent`), and the child calls the
  function before closing descriptors. Failures reach the parent through `errpipe_write` as
  `OSError:<hex errno>:` plus `noexec` before `preexec_fn`, `noexec:chdir` for the working
  directory, or `SubprocessError:0:Exception occurred in preexec_fn.`; the child then
  `_exit(255)`s. `close_fds` uses `close_range` between the kept descriptors on Linux and
  `proc_pidinfo(PROC_PIDLISTFDS)` into a stack buffer on macOS; otherwise every number below
  `_SC_OPEN_MAX` is closed.
- `pwd`/`grp` use the reentrant `get*_r` calls (the buffer doubles on `ERANGE`) and
  `get*ent` for `getpwall`/`getgrall`; strings decode with the filesystem encoding. The struct
  sequences are `pwd.struct_passwd`, `grp.struct_group`, `resource.struct_rusage` (registered
  `TypeKey`s).
- `resource` reports limits as signed `long long`s, so glibc's `RLIM_INFINITY` is `-1`. Limit
  arguments are any int up to `rlim_t`, or the negative value equal to `RLIM_INFINITY`.
  `EINVAL`/`EPERM` from `setrlimit`/`prlimit` (Linux only) become CPython's `ValueError`s.
  Audit events: `resource.setrlimit`, `resource.prlimit`.
- `fcntl.fcntl`/`ioctl` copy `str`/bytes-like third arguments of up to 1024 bytes, with
  `fcntl`'s overrun guard. `ioctl` with a writable buffer and `mutate_flag` writes the result
  back, or passes buffers over 1024 bytes directly. Audit events: `fcntl.fcntl`, `fcntl.ioctl`,
  `fcntl.flock`, `fcntl.lockf`. `termios.error` is a heap `Exception` subclass raised as
  `(errno, strerror)`.
- Constant tables come from `libc`. macOS names `libc` lacks carry CPython 3.14.6's macOS values.
  On Linux the GNU extensions carry their glibc/uapi values; that Linux list has not been checked
  against a Linux CPython.

## `unicodedata`, `_json`, `_csv`, `cmath`, `_statistics`, `_queue`, `_pickle`, `_locale`, `_suggestions` (ADR 0035)

Files: `crates/builtins/src/stdlib/{unicodedata,json,csv,cmath,statistics,queue}.rs`
(`json/{scanner,encoder}.rs`), tests `crates/builtins/tests/stdlib_<module>.rs`.

- **`unicodedata`** reads only the `unicode` crate. Module functions and `UCD` methods share
  one method table; the receiver selects the database (`unicode::*` for the module,
  `unicode::ucd_3_2_0::*` for the `ucd_3_2_0` instance, the only `UCD` instance). `normalize`
  and `is_normalized` apply CPython's quick check (current database only) before
  `unicode::normalization::normalize`. `_ucnhash_CAPI` is not exported.
- **`unicode` crate additions**: `normalization::{Form, Version, QuickCheck, quick_check,
  normalize}`, `ucd_3_2_0::{category, bidirectional, east_asian_width, combining, mirrored,
  decomposition, decimal, digit, numeric, name}`, `lookup_canonical` (no aliases) and
  `Rational::to_f64`. Regenerate with `python3.14 crates/unicode/generate.py`; the crate tests
  hold oracle checksums for both views and all normalization forms.
- **`_json`** follows `Modules/_json.c` operation for operation. The encoder writes one
  code-point buffer and returns a one-item tuple; it escapes strings inline when `encoder`
  is one of this module's two escapers (CPython's `fast_encode`), otherwise calls it.
  Errors carry CPython's `when serializing …` notes; recursion is bounded by
  `Rt::check_native_stack`. `JSONDecodeError` is built by importing `json.decoder`.
  A list or tuple's runs of immediates (finite floats, ints, `None`, bools), and nested
  lists and tuples of only those while the markers are still private, are written without
  the per-item dispatch. `_json.decode` has a trace body for a scanner without hooks or
  custom number parsers; an error or a `parse_constant` name declines it (before anything
  observable) and the interpreter's call raises CPython's error. A whole-document decode of
  an indented one-byte document first maps its whitespace (`objects::json::Blanks`, one bit
  per byte), so a gap is skipped by one lookup; `scan_once` on part of a string does not.
- **`_csv`** keeps the dialect registry and field limit as per-interpreter `StateKey`
  state; `Dialect`, `reader`, `writer` and `Error` are registered once per interpreter.
  Reader parsing state is local to each `__next__` call; the field list lives in the reader.
- **`cmath`, `_statistics`**: libm through `unsafe extern "C"` `safe fn` declarations, and
  `f64::mul_add` exactly where clang's `-ffp-contract=on` fuses CPython's C expressions.
  `cmath` converts arguments with `objects::complex::as_c_complex` (`PyComplex_AsCComplex`).
- **`_queue`**: items in a list field consumed from a head index; a blocking `get` on an
  empty queue parks with the GIL released until a `put` wakes it or the deadline passes.
- **`_pickle`** (`stdlib/pickle.rs`, `pickle/{pickler,unpickler}.rs`): a port of
  `Modules/_pickle.c` producing byte-identical output. `Pickler`/`Unpickler` payloads keep
  the memo, object stack and marks in `RefCell`s that are traced and never borrowed across a
  call into Python; output is built in a Rust `Vec<u8>` with CPython's framing and flushed to
  `file.write` once per `dump`. The module state captures `copyreg`'s dispatch table and
  extension registries, `_compat_pickle`'s mappings, `codecs.encode` and `functools.partial`
  at import, as CPython's module state does. Exact `Pickler`/`Unpickler` instances emulate
  the C types' `persistent_id`/`persistent_load` slots with getsets over instance fields.
- **`_locale`** (`stdlib/locale.rs`): `setlocale`, `localeconv`, `nl_langinfo`, `strcoll`,
  `strxfrm` and `getencoding` over the C library (`libc` plus `wcscoll`/`wcsxfrm`/`mbrtowc`
  declarations). CPython's startup `setlocale(LC_CTYPE, "")` runs once per interpreter on
  first need (`vm::program::ensure_ctype_locale`, ADR 0215): `init`, the locale encoding,
  `time.strftime`, and before native code (`capi::init`, `ctypes.dlopen`, Node-API addons,
  `bun:ffi`), so `locale.getlocale()` reports the environment's locale. C strings decode like
  `PyUnicode_DecodeLocale` (strict `mbrtowc` under the current `LC_CTYPE`, switched to the
  queried category exactly where `_localemodule.c` switches it). `strcoll` returns `wcscoll`'s
  value unchanged, as CPython does: only its sign is defined (glibc's vectorised `wcscmp`, the
  C locale's `wcscoll`, returns other magnitudes when a buffer lies near the end of a page, so
  the value varies with heap layout in both), and tests compare its sign.
- **`_suggestions`** (`stdlib/suggestions.rs`): `_generate_suggestions` over
  `vm::call::suggestion`, the same metric the native error renderer uses. Keyword-typo hints
  in `traceback` also need `SyntaxError._metadata` from the compiler.

## `posix` completeness (audited against CPython 3.14.6 on macOS)

`set(dir(posix))` on macOS equals the oracle's. `time`, `_signal`, `errno` and `_stat` also
match by name. The audit's additions are in `stdlib/posix/{process,vectored,metadata,terminal,
paths,linux}.rs`, plus `statvfs_result`/`waitid_result` in `records.rs`.

`posix.cpu_count()` uses the interpreter's configured CPU count before consulting the OS.
`sys._get_cpu_count_config()` exposes that value (or `-1`), so the standard library's
`os.process_cpu_count()` aliases `os.cpu_count()` when overridden rather than using affinity.

- Signatures follow the clinic definitions. Positional-only functions bind through
  `stdlib/clinic.rs` (`pread expected 3 arguments, got 2`). Keyword-capable ones use `posix`'s
  binder, which, like `_PyArg_UnpackKeywords`, checks the total argument count before the
  positional count. The `W*` status macros take `status=`; `register_at_fork()` with no
  arguments raises `At least one argument is required.`. In `time`, the `METH_VARARGS` functions
  keep `PyArg_ParseTuple`/`PyArg_UnpackTuple` wording and unqualified
  `name() takes no keyword arguments`.
- Interrupted system calls are retried after `VmThread::service_poll` (PEP 475), so signal
  handlers run and may raise. `waitpid` does the same. `mkfifo`/`mknod` errors carry no filename;
  `chown`/`chflags`/`statvfs`/`pathconf` path errors do. `listdir(fd)` errors name the
  descriptor.
- `wait3`/`wait4` import `resource` and return its `struct_rusage`. `waitid` returns `None` when
  `WNOHANG` finds no state change.
- Vectored I/O (`readv`, `writev`, `preadv`, `pwritev`, `readinto`) copies each Python buffer
  into owned storage around a single system call, so no export is held while handlers run. The
  kernel still sees CPython's iovec list: an empty list fails with `EINVAL`.
- Device numbers use `_Py_Dev_Converter` (`-1` is `NODEV`) and are returned as unsigned
  64-bit values.
- `device_encoding(fd)` is `'UTF-8'` for a terminal (x2 assumes a UTF-8 locale), `None`
  otherwise. `_inputhook()` returns 0 and `_is_inputhook_installed()` is `False`: x2 installs
  no input hook.
- Fork: `os.fork`/`os.forkpty`, and `_posixsubprocess` when it has a `preexec_fn`, call
  `posix::after_fork_child` in the child before the `after_in_child` hooks. The child keeps only
  the forking thread, which becomes its main thread (`thread::after_fork_child` →
  `VmThread::after_fork_child`): the other thread states are freed, the GIL, parking lot and
  import locks are fresh, and every other `_ThreadHandle` is marked done, so `threading`'s
  `_after_fork` and `join()` of a vanished thread return (CPython `_PyThread_AfterFork`). Heap,
  frames and module state carry over unchanged. Signals tripped in the parent are forgotten
  (`signal::after_fork_child`: the pending bits and the `POLL_SIGNAL` request), as CPython's
  `_PySignal_AfterFork` does; dispositions, handlers and the wakeup descriptor are inherited.
  Python-level state (threading, random, logging) resets through `register_at_fork`
  (`before` hooks last-registered first, the others in registration order). In the parent of
  a fork from a process running several Python threads, after the `after_in_parent` hooks,
  `fork()`/`forkpty()` warns `DeprecationWarning: This process (pid=N) is multi-threaded, use
  of fork() may lead to deadlocks in the child.` (a warning turned into an error propagates;
  the child pid is then lost, as in CPython). The import lock (`_imp.acquire_lock`) is taken
  after the `before` hooks and released in both processes before the `after_*` hooks, so the
  child never sees a module another thread is importing; after the exit hooks (`sys.is_finalizing()`)
  `fork`/`forkpty` raise `PythonFinalizationError: can't fork at interpreter shutdown`.
- Linux (`linux.rs`, from `libc` names, not checked against a Linux CPython):
  - `pipe2`, `eventfd`, `eventfd_read`, `eventfd_write`
  - `timerfd_create`, `timerfd_settime`, `timerfd_settime_ns`, `timerfd_gettime`,
    `timerfd_gettime_ns`
  - `memfd_create`, `splice`, `copy_file_range`, `fdatasync`, `posix_fallocate`,
    `posix_fadvise`
  - `getxattr`, `setxattr`, `listxattr`, `removexattr`
  - `sched_getaffinity`, `sched_setaffinity`, `pidfd_open`, `getrandom`, `unshare`, `setns`
  - `getresuid`, `getresgid`, `setresuid`, `setresgid`

## `pyexpat` (from scratch, expat 2.8.1 behaviour)

`crates/builtins/src/stdlib/pyexpat.rs` + `pyexpat/{engine,dtd,scan,text,errors,parser}.rs`.
A non-validating XML 1.0 (fifth edition name classes) + Namespaces parser. `engine::Core`
decodes input (UTF-8, UTF-16 by BOM/pattern, ISO-8859-1, US-ASCII natively; other declared
or forced encodings through a 256-entry table built with Python's codecs, as CPython's
unknown-encoding handler: multi-byte codecs raise `ValueError`), scans one token per step
and queues events carrying the expat event position; `parser.rs` dispatches them to the
Python handlers (read fresh before every event, so handlers may change handlers).
- Positions: lines/columns count characters (a BOM is column 0), byte indexes count input
  bytes; events from internal entities report the outermost reference.
- Character data is delivered up to the end of the available input, split at newlines and
  references, exactly as expat; `buffer_text` buffers UTF-8 bytes and flushes before other
  handlers and at the end of every `Parse`. Expat's reparse deferral is emulated (a call
  that consumed nothing is not retried until the unparsed input doubles).
- Unhandled markup goes to `DefaultHandler`/`DefaultHandlerExpand` token by token; a set
  `DefaultHandler` stops internal-entity expansion.
- Billion-laughs protection counts expanded entity text against the input bytes.
- `xml.etree.ElementTree` runs on the pure-Python `XMLParser`/`TreeBuilder` (no
  `_elementtree`): correct, but parsing allocates Python `Element` objects through Python
  code and is several times slower than CPython's C accelerator.

## `_hashlib` and `_hmac`

`crates/builtins/src/stdlib/hashlib.rs` (+ `hashlib/{digest,extra}.rs`) and `hmac.rs`.
Digests come from the shared engines in `hash/` plus RIPEMD-160, SM3 and SHA-512/224,
SHA-512/256 (`extra.rs`). Names resolve like OpenSSL: Python names exactly, then OpenSSL
aliases case-insensitively. PBKDF2 and scrypt (RFC 8018/7914) run natively; scrypt's
memory limit follows OpenSSL (`128·r·(N+p+2)` bytes against `maxmem`, default 32 MiB).

## Python 3.15: native modules m–z (ADR 0043)

- **Time conversions** (`stdlib/time.rs`: `Round`, `object_to_ns`, `object_to_time_t`,
  `object_to_fraction`): one port of 3.15's `Python/pytime.c` used by `time`, `select`,
  `_socket`, `_thread`, `_queue`, `signal` and `posix.utime`. `__index__` values convert as
  ints; anything else through `float()` (`__float__` objects are accepted); errors are
  `must be real number, not T`, `timestamp out of range for C PyTime_t` (durations) and
  `timestamp out of range for platform time_t` (timestamps). Select-family wrappers say
  `timeout must be a real number or None, not T`.
- **`clinic.rs`**: `u32_mask` (`I`) warns `DeprecationWarning("integer value out of range")`
  outside `[-2**31, 2**32-1]`; `ssize` overflows with `Python int too large to convert to C
  ssize_t`.
- **`math` / `_math_integer`** (`math.rs`, `math_integer.rs`): `fmax`, `fmin`, `isnormal`,
  `issubnormal`, `signbit`; the integer functions live in `_math_integer` (`__name__ ==
  'math.integer'`, spec name `_math_integer`), `math` copies the same function objects and
  publishes the module as `math.integer` and `sys.modules['math.integer']`.
- **`marshal`**: version 6, frozendict type code `'}'` (referenceable once complete, like
  slices).
  Code objects use type code `'C'` (ADR 0079): a kind byte, then the `compiler::cache` blob
  of `vm::code::to_unit(code)` (kind 0, verified when loaded) or the `types.CodeType` fields of
  a stand-in (kind 1) or a twin's fields followed by its original code object (kind 2).
  Kinds 1 and 2 are referenceable once rebuilt; CPython's `'c'` is refused.
- **`_pickle`**: global names are mangled (`A.__B` → `A._A__B`) before lookup and output.
  Consecutive `BINFLOAT` opcodes in numeric lists share one output reservation. A run
  stops at the same opcode boundary as individual writes; decoding never reads across
  the current frame to extend a run.
  An entire marked float batch followed by `APPENDS` writes directly into an exact
  list. The unpickler leaves subclasses, mixed stacks and nested MARKs on the
  ordinary opcode path. Small tuple construction can take its final integer or
  memo reference directly, without pushing it first.
  The pickler reuses a tuple's vacant memo slot only while the memo epoch is
  unchanged; recursive element saves and memo edits invalidate that hint. Small
  `TUPLE1`/`TUPLE2`/`TUPLE3` groups of immediate operands decode within one frame.
- **`_sre`**: `Pattern.prefixmatch`/`Scanner.prefixmatch` (`match` is an alias whose
  argument errors name `prefixmatch`); locale-ignoring sets test both cases per member.
  Searches skip only starts ruled out by the executable pattern, not by caller-supplied
  `INFO` hints. On one-byte subjects, selective class/alternation prefixes can reject
  sixteen starts at a time using SSSE3 or NEON, thirty-two with AVX2. Surviving
  candidates still pass the scalar prefix check in left-to-right order; captures and
  continuations run in the backtracking engine. A pattern tiers up from SRE words to
  `crates/regex` only once its matches have taken `regex::tier::WARM_WORK` SRE steps, or
  for an unanchored search spanning at least `regex::tier::LONG_SEARCH` units (ADR 0216);
  JavaScript `RegExp` and the Rust API follow the same policy between `crates/regex`'s
  interpreter (or the JavaScript backtracker) and its lazy DFA and JIT. The leaf
  `_x2_re.compile_source(pattern, flags)` behind x2's `re` (ADR 0216) returns the pattern
  `re._compiler.compile` would, compiled in Rust, for an exact `str`/`bytes` pattern and
  exact `int` flags, or `None` wherever the Python compiler would raise or warn, for
  `re.DEBUG`, `\N{...}`, non-ASCII group names and nesting deeper than 50 groups.
  Its AArch64 and x86-64 kernels specialize on one-, two-, or four-byte units and have a
  bounded backtracking stack. Unsupported SRE translations (including locale-dependent
  predicates) stay on SRE; a native bailout is not a negative match.
  Traced calls and mutable buffer exports can take the bounded native slice too. They
  decline at its first poll rather than invoking Python with borrowed storage.

  **Incremental search (x2 extension):** `s = re.compile(pattern).stream()`,
  `s.push(chunk)`, `s.matched`. After every push the boolean answers whether the *whole
  prefix so far* contains a match, not whether the last chunk matched. For `foo$`,
  pushing `"fo"`, `"o"`, `"x"` yields `False`, `True`, `False`. Chunks are not retained.
  Streams report existence, not captures, and decline patterns outside the bounded
  regular subset rather than returning approximate results. JavaScript/TypeScript expose
  `RegExp.prototype.stream()` (independent of `lastIndex`); Rust exposes `Regex::stream()`
  and `BytesRegex::stream()`. In JS Unicode mode a surrogate pair can span pushes.

  JS `RegExp.test` with a non-global, non-sticky matcher needs only a boolean. A
  single positive BMP range (or literal) excluding surrogates can be searched directly
  in all VM string widths. When both non-multiline anchors enclose a repetition of
  that atom, count and membership suffice. The shared compiled program records these
  plans; case folding and other patterns stay on the matcher. The trace requires a
  primitive string, integer `lastIndex` and an intrinsic `exec` proven by method
  lookup, never by invoking a getter. Ordinary calls still coerce the input before
  reading `exec` and coerce `lastIndex` when running the built-in matcher.

  Global JS `match` and literal replacements need only group zero. On Latin-1 input
  an exact fixed-width filter visits non-overlapping spans directly; otherwise native
  matching reuses its private capture registers between hits. A capture-free top-level
  alternation settles a filter candidate by its first byte when every arm that byte can
  begin is a fixed run of byte classes (the `\n` of `>.*\n|\n`): those arms are tried in
  order, and only bytes that some other arm may begin reach the matcher. A literal
  replacement of a Latin-1 subject collects the changed spans and writes the result once
  at its exact length. An unbounded run between
  two byte delimiters can use direct byte searches if the run accepts exactly the
  bytes other than the closer, respecting its minimum length. Sticky misses stop the
  scan; an empty match advances one character, including both units of a Unicode pair.
  For an ordinary search for a bare greedy `atom+`, even a long fixed-width subject
  can stay in the native matcher: failed starts test one unit, and the first successful
  run has no suffix to backtrack into. Polling, explicit budgets and bounded native
  slice requests retain their limits.

  The design combines [Irregexp's tier-up policy](https://v8.dev/blog/regexp-tier-up)
  and [Yarr's specialized matcher and bounded candidate checks](https://github.com/WebKit/WebKit/blob/main/Source/JavaScriptCore/yarr/YarrJIT.h)
  with pi's `regex/dfa.ts` and `regex/jit.ts`: cache hot byte transitions, emit native
  scan loops for known transitions, and leave unknown transitions to the DFA. The
  incremental engine instead carries a bounded Thompson frontier across chunks, so it
  can handle Unicode and end-sensitive assertions without saving previous text.

  On macOS arm64, each compiling thread packs immutable native matcher and DFA
  kernels into 64 KiB `MAP_JIT` slabs. Blocks can be executed or dropped on other
  threads; the last block releases its slab. Oversize kernels get their own
  page-rounded mapping. Publication switches only the writer's W^X mode and
  flushes the new instructions. Hosts with process-wide page protection keep
  separate mappings so compiling a neighbor cannot interrupt an executing kernel.
- **`_struct`**: `Zf`/`Zd`, non-ASCII formats raise `ValueError`, `__new__` compiles the
  format (subclass `__init__` arguments only warn), explicit re-`__init__` warns
  `FutureWarning`, `format`/`size` are members, clinic-style `pack`/`pack_into` errors.
- **`_warnings`**: 3.15 `_warnings.c` semantics (exact Warning type check, `not class 'X'`,
  no filename-derived module, `module=`/source line passed to `WarningMessage`,
  frozendict `module_globals`).
- **`mmap`** (`flush(offset, size=-1, /, *, flags)`, `MS_*`, `set_name`, `size()` of
  anonymous/untracked maps, conversions before bounds checks), **`zlib`**
  (`adler32_combine`, `crc32_combine`, deprecated `__version__` via module `__getattr__`),
  **`resource`** (unsigned limits, `RLIM_SAVED_*`), **`posix`** (`NODEV`, METH_O
  `_path_splitroot_ex`, `count cannot be negative`), **`pyexpat`** (2.9.0, no reentrant
  `Parse`/`ParseFile`, handler-return notes), **`_opcode`** (3.15 tables, no
  `ENABLE_SPECIALIZATION_FT`), **`_queue`** (`SimpleQueue.__sizeof__`), **`_thread`**
  (`lock()`/`RLock()` reject arguments), **`_random`** (immutable `Random`), **`_socket`**
  (3.15 `setsockopt` checks).

## Python 3.15: native modules a–l (ADR 0046)

Changes measured against CPython 3.15.2 (`Modules/*.c` of the v3.15.2 tag); the comparison
tool is `corpus/tools/native_diff.py` (`dump` under any interpreter, `diff`, `compare`).

- **`binascii`**: `a2b_base32`/`b2a_base32`, `a2b_ascii85`/`b2a_ascii85` (`foldspaces`,
  `adobe`, `pad`, `wrapcol`), `a2b_base85`/`b2a_base85` (custom alphabets: Z85), the ten
  `*_ALPHABET` constants, and the new keywords: `a2b_base64(strict_mode, padded, alphabet,
  ignorechars, canonical)` (strict by default exactly when `ignorechars` is given),
  `b2a_base64(padded, wrapcol, newline, alphabet)`, `a2b_hex`/`unhexlify(ignorechars)`.
  Decoders follow 3.15's state machines and messages (`Excess data after padding`,
  `Non-zero padding bits`, `Odd number of hexadecimal digits`, ...); `wrapcol` rounds to
  whole groups (4, 8 or 5 characters; Ascii85 wraps exactly and keeps `~>` together);
  `size_t` arguments refuse negatives; `bytes_per_sep` is a `Py_ssize_t`; `sep` follows
  `_Py_strhex_impl` (`sep must be str or bytes.`).
- **`array`**: typecodes `e` (binary16, `PyFloat_Pack2`/`Unpack2`, `float too large to pack
  with e format`), `Zf`/`Zd` (complex of two floats/doubles); `typecodes` is a tuple;
  machine format codes 22–27; non-`str` typecodes raise `array() argument 1 must be str`.
  As in CPython, `append`/`insert`/`extend` of a too-large `e` value grow the array before
  raising.
- **`_json`**: `make_scanner` reads `array_hook` (after `object_pairs_hook`); the encoder
  treats `frozendict` (and subclasses) as mappings; clinic-style `scanstring` and
  `encode_basestring*` messages; a `\uXXXX` escape may end the input.
  The scanner borrows one-byte text for numeric tokens; hooks still receive Python strings
  and errors report code-point positions. Compact encoding writes UTF-8 directly and
  switches to code-point storage when an unescaped surrogate requires it.
- **`_codecs`**: `_normalize_encoding`; the registry key keeps everything but lowers ASCII
  letters and turns spaces into hyphens (`normalizestring`).
- **`_collections`**: native `OrderedDict` (`odict_keys`/`odict_values`/`odict_items`
  views, `odict_iterator`); `defaultdict | frozendict`.
- **`gc`**: `get_stats()` entries and callback info carry `candidates` and `duration`.
- **`faulthandler`**: keyword-only `max_threads` on `dump_traceback`, `enable`,
  `dump_traceback_later` and `register`; clinic conversions (`repeat`/`exit` are bools,
  `signum` a C `int`); 3.15 timeout conversion; thread names in dump headers.
- **`_hashlib`/`_hmac`/`_blake2`/shared engines (`hash.rs`)**: `unsupported hash algorithm
  NAME` messages (OpenSSL-prefixed after a failed fetch), XOF refusals for HMAC, the
  `string=` keyword warns `DeprecationWarning`, XOF lengths are `Py_ssize_t`
  (`length cannot be negative`, `digest length is too large`), BLAKE2 3.15 parameter
  messages and check order, scrypt messages.
- **`_io`**: `FileIO.mode` is `wb+` for `w+`, `readall()` refuses arguments, uninitialised
  `TextIOWrapper.closed` is `True`, `buffer` is a getset raising when detached,
  `StringIO.truncate(pos)` converts like `PyLong_AsLong`, the default text encoding is
  `utf-8` in UTF-8 mode and `nl_langinfo(CODESET)` (`_locale.locale_encoding`) otherwise;
  standard streams use `surrogateescape` in UTF-8 mode.
  Exact unshadowed `TextIOWrapper.write` with its private UTF-8 encoder appends to the
  pending buffer directly. `print` still resolves every write separately: a callback can
  replace `write` between the argument and the newline. "Unshadowed" means the instance
  dict has no `write` key: other instance attributes (the `mode` that `sys.stdout` and every
  file from `open()` carry) do not disable the direct path.
  A fused ASCII formatting-and-write plan is laid out in the sink caller's stack
  workspace; its piece table and digit buffer are not copied back as a return value.
- **HTTP header reads**: the `http.client` port's `parse_headers` decodes ordinary Compat32
  fields directly from an exact `BufferedReader`'s read-ahead, advancing the stream only
  through the blank line and only on success, or line by line through `readline` (see
  "`http.client`, `http.server`, `socketserver`"). Split headers, MIME/defect handling and
  active tracing keep the `email` parser; the limits raise as the source does.
- **`_locale`**: `getencoding()` ignores UTF-8 mode; `setlocale(category, locale=None, /)`.
- **`_bisect`**, **`itertools`**: `lo`/`n`/`r cannot be negative`, checked while binding.
  `bisect_left`/`bisect_right` of a float in an exact list or tuple (no `lo`, `hi`, `key`)
  run `objects::float::bisect`: the textbook probes with CPython's comparisons (`a[mid] < x`
  on the left, `not x < a[mid]` on the right, so NaN keys and items land where CPython puts
  them), executed a fixed number of times (the length's bit count; an iteration after the
  bounds meet selects nothing). A probed item that is neither an exact float nor an immediate
  int (which compares exactly as the float it converts to) hands the whole search to the
  generic one. Traces call the same search as the `bisect_scalar` leaf
  (jit.md §11); `insort_left`/`insort_right`
  into an exact list run the same search and `list.insert` as their trace body. Exact int,
  str and bytes keys (and an exact bytes sequence) run the same
  probes (`objects::float::bisect_by`); ints that fit a machine word compare directly, and
  a wider key or probed item restarts the probes with the general int order.
- **`_abc`**: an instance without `__class__` checks its type. **`_csv`**: dialect
  attribute errors other than `AttributeError` propagate. **`fcntl`**: buffer arguments
  over 1024 bytes are passed through a heap copy (no length error).

## `_bz2` and `_lzma` (ADR 0049)

`stdlib/bz2.rs` and `stdlib/lzma.rs` port CPython 3.15.2's `_bz2module.c`/`_lzmamodule.c`
over the system libbzip2 (1.0.8) and liblzma (xz 5.x) through hand-written declarations.
`BZ2Compressor(compresslevel=9, /)`, `BZ2Decompressor()`, `LZMACompressor(format, check,
preset, filters)`, `LZMADecompressor(format, memlimit, filters)`, `is_check_supported`,
`_encode_filter_properties`, `_decode_filter_properties`, `LZMAError` and every
`FORMAT_*`/`CHECK_*`/`FILTER_*`/`MF_*`/`MODE_*`/`PRESET_*` constant match CPython, including
messages, `max_length`/`needs_input`/`eof`/`unused_data`/`check` semantics and filter
specifier parsing. bzip2 output is byte-identical to CPython's; xz output is whatever the
system liblzma produces. `bz2.Output` is the shared `_BlocksOutputBuffer` equivalent
(`Output::new(max)` for `InitAndGrow`, `Output::with_size(n)` for `InitWithSize`).

## `_zstd` and `_dbm` (ADR 0086)

`stdlib/zstd/` ports CPython 3.15.2's `Modules/_zstd` file by file (`mod.rs` = `_zstdmodule.c`,
`dict.rs`, `compressor.rs`, `decompressor.rs`; `ffi.rs` the libzstd declarations, `docs.rs` the
docstrings): `ZstdDict`, `ZstdCompressor` (`CONTINUE`/`FLUSH_BLOCK`/`FLUSH_FRAME`,
`last_mode`, `set_pledged_input_size`, `nb_workers`), `ZstdDecompressor`, `ZstdError`,
`train_dict`, `finalize_dict`, `get_param_bounds`, `get_frame_size`, `get_frame_info`,
`set_parameter_types` and the `ZSTD_*` constants. It is compiled and registered only under
`cfg(x2_zstd)`, which `crates/builtins/build.rs` sets when it finds a libzstd for the target.
Dictionary content and digested dictionaries are shared through `Rc<DictData>`, held by every
context that loaded them.

`stdlib/dbm.rs` (macOS only) ports `_dbmmodule.c` over libSystem's `ndbm`: `open`, `error`
(`OSError`), `library`, and the `_dbm.dbm` type (not instantiable, no sequence fallback).

## `_interpreters`, `_interpqueues` and `_interpchannels` (ADR 0089)

`stdlib/{interpreters,interpqueues,interpchannels}.rs` port CPython's subinterpreter modules.
The bundled Python sources in `stdlib/interp_glue/` hold argument checks, exception classes,
config namespaces and object encoding. At build time x2 compiles and verifies their bytecode
with the `<frozen NAME>` filenames. Each interpreter loads fresh code objects and executes the
glue through `builtins.exec`. If audit hooks are active, either builtin is replaced, the
caller's normal `compile()` options differ, or native stack space is low, initialization
uses `builtins.compile` on the same bundled source.

- **Wire values.** Only `None`, `bool`, `int`, `float`, `str` (lone surrogates kept), `bytes` and
  tuples of them cross heaps, copied into `interpreters::XiData` in the source interpreter and
  rebuilt in the target. The Python layer encodes every object as `(kind, payload)`: 0 an atom
  (ints limited to 64 bits: `NotShareableError: N does not support cross-interpreter data` from
  `OverflowError: try sending as bytes`), 1 a tuple (items encoded one by one; a failing item is
  wrapped in the tuple's `NotShareableError`), 2 pickled bytes plus `__main__.__file__`, 3 a
  stateless function's marshalled code (no defaults, closure or globals other than builtins;
  rebuilt over the target's `__main__`), 4 a shared `memoryview` (`_x_pin` keeps it in
  its owner's `_interpreters.pins` and describes its export; `_x_view` builds a native
  `CrossInterpreterBufferView` over the same memory, whose finalizer flags the pin for the owner
  to drop on its next `_interpreters` call), 5 a registered class (queues, channel ids and ends).
  Strict mode (`exec`'s `shared`, `set___main___attrs`, `put(fallback=0)`) refuses everything
  else; full fallback (`call`, queues by default) tries functions, then pickle, then re-raises the
  strict error. Unpickling a missing `__main__` attribute retries with the source's `__main__`
  file run as `<fake __main__>`.
- **Running.** `_x_run(id, request)` enters the target (`vm::interpreters::enter`) and calls the
  target's request handler (`_target`, imported on first use) with the rebuilt request; it
  replies `('ok', item)`, `('exc', snapshot)`, `('notshareable', msg, snapshot)` or
  `('error', msg, snapshot)`. Snapshots are `(name, qualname, module, str(exc), errdisplay)`, the
  display from `traceback.TracebackException(save_exc_type=False, lookup_lines=False)`.
- **Queues** live in a process-global registry (ids from 1, newest first in `list_all`); items
  remember the interpreter that put them, and that interpreter's teardown applies their unbound
  ops (1 remove, 2 error, 3 `UNBOUND`). A queue object crosses as its id, binding the queue while
  in flight; the target builds its own registered `Queue` class (`_register_heap_types`,
  importing `concurrent.interpreters._queues` when needed).
- **Channels** (`stdlib/interpchannels.rs`): a process-global registry (ids from 0, newest
  first) of channels with per-interpreter send/recv ends and CPython's close/closing/release
  rules and error codes; a blocking `send` waits on a condition variable in 20 ms slices with
  the caller's GIL released, servicing signals between slices; `ChannelID` is a glue class whose
  finalizer releases the channel; `ChannelInfo` is a struct sequence built in Rust.
- Main-interpreter-only state: the signal bridge is claimed only by the main interpreter;
  `syslog.openlog`/`closelog` and an implicit open by `syslog.syslog` raise CPython's
  `RuntimeError` in subinterpreters; `os.fork` and `os.execv`/`execve` follow `allow_fork` /
  `allow_exec`; `_thread.daemon_threads_allowed()` and `_thread._is_main_interpreter()` read the
  configuration; `socket.setdefaulttimeout` is per interpreter (a `StateKey`).

## `_asyncio` (ADR 0111)

`stdlib/asyncio.rs` ports CPython 3.15.2's `_asynciomodule.c`. `Future` (registry key
`FUTURE_TYPE`) and `Task` (`TASK_TYPE`, a subclass) are `Instance` types: fields 0–12 are the
C `FutureObj` members (`UNBOUND` is `NULL`; field 11 the state, 12 the bit fields as a small
int), 13 the `__dict__`, and a Task adds 14–19 (`fut_waiter`, `coro`, `name` — an int until
`get_name()` formats `Task-N` —, `context`, the cancel count, the registry token).
`FUTURE_ITER_TYPE` and `STEP_WRAPPER_TYPE` are the C helper types. The running loop and task
are the per-thread state keys `asyncio.running_loop` / `asyncio.running_task`; `_asyncio.tasks`
maps registry tokens to weak references of registered native tasks (`all_tasks`).
`contextvars::copy_current` (`PyContext_CopyCurrent`) and `contextvars::is_context`
(`PyContext_CheckExact`) serve it; `VmThread::thread_state_where(key, value, wanted)` finds
another thread's per-thread state for `current_task(loop)`.
