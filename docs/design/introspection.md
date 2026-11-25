# Introspection: the JIT, the bytecode and the counters from a script

Status: accepted (slices 1–3; later work is listed in §10). Record: [ADR 0204](../adr/0204-introspection.md).
Contract: [jit.md §10.9](../contracts/jit.md#109-script-side-introspection-adr-0204).
Code: `crates/jit/src/introspect/` (`_jit`, `x2:jit`), `crates/builtins/src/
stdlib/x2_introspect.rs` and `crates/compiler/src/disasm/parse.rs` (`_x2`, `x2:code`),
`crates/pal/src/counters.rs`.

## 1. Why

A performance experiment today is a rebuild: change the recorder or an optimiser, build, run
`cargo x ops` or `--jit-dump=asm` in a subprocess, read text. The engine, the baseline tier, the
IR, the listings and the bytecode are all there in the process, but a script reaches three
counters (`bun:jsc`) and a bytecode listing (`_x2.dis`). This design gives a script the same
view the CLI flags give, as data, plus three ways to put code in without a rebuild: edited IR
re-installed at a trace's anchor, bytecode assembled from the listing format, and runtime
switches for the recorder and optimiser. Instruction counters read in-process make the
`ops.py` subtraction trick a function call.

The template is LuaJIT's script side: `jit.util.traceinfo/traceir/tracesnap/tracemc`,
`jit.opt.start("-sink", "hotloop=10")`, `jit.attach(cb, "trace")`. x2's engine is shaped like
LuaJIT's, so its introspection is too. Where V8 (`%OptimizeFunctionOnNextCall`,
`%HaveSameMap`) or JSC (`$vm`, `bun:jsc`) has a name for the same thing, §9 lists it.

## 2. What exists

| Piece | Where | Reachable from a script today |
|---|---|---|
| Bytecode listing (`--dump=bc` format), code tables, live sets, IC state (`adaptive=True`) | `_x2.dis`, `code_info`, `live_sets` (`x2_introspect.rs`, `dis_view.rs`) | Python; JS through `py:_x2` |
| Tier controls and three per-code counters | `bun:jsc` → `internal:jsc` (`jsc.rs`): `JitPolicy`, `trip_next_entry`, `CodeCounters` | JS |
| IR text ⇄ `IrBuf` | `ir::dump`, `ir::parse` (jit-ir.md §8): `parse(dump(t)) == t` | no |
| Annotated machine-code listing | `jit::listing::Listing` (notes by offset: region, source, bytecode/exit, IR) + `isa::decode` | no (stdout with `--jit-dump=asm`) |
| Per-trace state | `trace::Trace`: exit counts, entries, links, layout, floor, listing | no |
| Baseline record | `baseline::Record`: word→offset map, generic steps, misses, recompiles; `Tier::inspect` | no |
| Engine stats, options, knobs | `engine::{Stats, Options, Knobs}`; `OptFlags` fixed to `ALL` (`opt/mod.rs:184`) | no |
| Trace events | `Engine::dump_trace` (one choke point, `engine.rs:2172`) | stderr only |
| Every JIT region with title and bytes | `crash::Snapshot::take` | crash reports only |
| Code object → unit → code object | `vm::code::to_unit`, `compiler::verify`, `vm::code::load` | no |
| Process instruction counts | `corpus/tools/counters.py` (outside the process) | no |

Two facts fix the layout. `builtins` does not depend on `jit`, so the JIT natives live in
`crates/jit` and register themselves when the engine is installed (`vm::import::
register_native`). `#[native]` (ADR 0201, `vm::binding`) gives one Rust body a Python and a
JavaScript definition, so every function and class below is written once.

## 3. Modules and bindings

| Language | JIT | Code objects and counters |
|---|---|---|
| Python | `_jit` (native, registered by `jit::install`) | `_x2` (existing module, grows) |
| JavaScript | `x2:jit` = `lib/ts/x2/jit.ts` over `internal:jit` | `x2:code` = `lib/ts/x2/code.ts` over `internal:x2` |

- Every function is `#[native]`: `name::PY` goes into the Python module's table, `name::JS`
  into the `internal:` natives dict (`js_runtime::add_natives`). JavaScript names are the
  macro's camelCase (`trace_at` → `traceAt`). Classes (`Trace`) are `#[native(module =
  "_jit")]` structs installed in both languages (`Trace::PY.install(vm)`, `Trace::JS`).
- Results are Rust report structs converting through `IntoReturn<L>`: a dict, list, `bytes` or
  `str` in Python; a plain object, array, `Uint8Array` or string in JavaScript. `vm::binding`
  gains `Object<L>`, `Array<L>` and `Bytes<L>` builders (the `Language` trait learns to make
  each language's containers) and `IntoReturn<L>` for `Vec<T>`, `String` and `Box<[u8]>`. A
  body never knows which language called it.
- Registration hooks the `jit` crate needs from `vm`: `js_runtime::register_internal(name,
  init)`, consulted at the end of `import_specifier`'s `internal:` chain; `x2` joins the
  library packages in `build_tslib.rs` (`x2:jit`, `x2:code`) with aliases in `resolve.rs`.
- Arguments: a function is given as the function or its code object (`fn.__code__`, a JS
  function's code through `code_of`), a pc as a word offset as the listings print it.
- Without an engine (`--jit=off --baseline=off`) every `_jit` function raises `RuntimeError:
  no JIT engine` (JS: `Error`). The engine is reached through `VmThread::jit_engine_ptr()`
  and `as_any().downcast_ref::<Engine>()`; its `RefCell`s are read with `try_borrow` and a
  failure raises `RuntimeError: engine busy` (never a panic).
- Nothing the module adds is read by an engine decision (jit.md §10.5 "Determinism"). A
  script that changes options is a script that changes options; `--jit-dump=trace` of two
  runs of the same script still agree.

## 4. `_jit` / `x2:jit`

### 4.1 Reading

| Function | Result |
|---|---|
| `enabled()`, `tiers()` | whether an engine runs; `{jit, baseline}` |
| `stats()` | `engine::Stats` by name, plus `mcode_used`, `mcode_limit`, `traces` (live), `retired` |
| `options()` | `hotloop`, `hotexit`, `maxmcode`, `stress`, `seed`, `dump`, `retain`, every knob, every `OptFlags` pass |
| `traces()`, `trace(id)`, `traces_of(fn)`, `trace_at(fn, pc)` | `Trace` handles; a retired generation's traces are included with `retired: true` |
| `baseline(fn)` | `None`, or the record: `address`, `bytes` (machine code), `map` (code offset per word, 0 = none), `hot`, `pool`, `generic` (words run as generic steps with their opcode), `misses`, `recompiles`, `reentry` |
| `tier(fn)` | how the next call runs: `"interp"`, `"baseline"`, `"trace"` (entry anchored) |
| `tier_here()` | how the caller runs now: `"trace N"` when a trace activation whose root or inlined frame is the caller's is on the native stack, `"baseline"` when the tier has a running activation and the caller's code has a record, else `"interp"` |
| `disasm(data, address=0)` | `[(offset, length, text, target)]` over `isa::decode` of the host ISA |
| `events()` | the queued events, drained (§4.4) |

`Trace` is a sealed `#[native]` class holding `(id, generation)`. Every method resolves the
live `Rc<Trace>` through the engine (`Engine::trace(id)`, or the retired list); a trace of a
flushed generation raises `LookupError` (JS: `Error`). Properties: `id`, `kind` (`loop`,
`entry`, `stitch`, `side`), `code`, `anchor` (pc), `parent` (`(trace, exit)` or `None`),
`title` (the `--jit-dump` title), `retired`. Methods:

| Method | Result |
|---|---|
| `info()` | `entries` (slow), `fast_entries`, `runs`, `timed`, `bytes`, `address`, `entry`, `link` (`loop`, `stop`, `return`, `call`, `stitch`, `root`), `floor`, `max_top`, `max_frames`, `root` (tree root id), `self_link`, `recursive`, `int_slots`, `carried_slots` |
| `exits()` | one record per exit: `exit`, `pc`, `kind`, `count`, `side` (linked side trace id, 0), `aborts`, `depth` (inlined frames), `sunk`, `stores`, `fast` (promoted) |
| `ir(plain=False)` | the IR text as recorded and optimised, before assembly (`plain`: before the loop optimisation); raises unless retained (§4.3) |
| `mcode()` | the machine code bytes (body, stubs, data) |
| `layout()` | `start`, `entry`, `loop`, `stubs`, `data` offsets and the exit-stub stride |
| `listing()` | the notes: `[(offset, kind, text)]`, kinds `region`, `source`, `bytecode`, `ir`; raises unless retained |
| `disasm()` | `[(offset, length, text, target)]`, branch targets named as the dump names them (`exit 12`, `-> loop`) |
| `render()` | the `--jit-dump=asm` text of the trace |
| `flush()` | retires the trace (§4.2) |
| `reinstall(text)` | §5 |

`listing()`, `ir()` and `render()` need the engine to retain what the dump prints. A trace
installed before `retain("ir,asm")` was set has none of it: `install` says so.

### 4.2 Control

| Function | Effect |
|---|---|
| `on(fn)`, `off(fn)` | clears or sets `JitPolicy::NO_TRACE` (`off` = `bun:jsc` `noFTL`); `off` also retires the traces anchored in `fn` |
| `no_inline(fn, flag=True)` | `JitPolicy::NO_INLINE` |
| `trip(fn)`, `trip_loop(fn, pc)` | the next `ENTER`, or the next back edge to the header at `pc`, trips its counter (`Code::trip_next_entry`, `loop_counter`) |
| `flush(fn=None)` | retires every trace anchored in `fn`'s code (`Engine::retire`, permanent, links cut as for a dead-end root) and invalidates the traces that registered `fn`'s function object as a dependency (`Engine::invalidate`, ADR 0085: the ones that inlined it); with no argument `JitEngine::flush`: every trace, every anchor unpatched |
| `compile_baseline(fn)`, `drop_baseline(fn)` | compiles `fn` in the baseline tier now: a new `Tier::compile_now` over `compile_for` with an interpreted caller and the cost verdict bypassed (as `--baseline=always` does), the code prepared first (`vm::code::prepare`); or drops its record and slot |
| `opt(*switches)` | §4.3 |
| `dump(kinds)`, `retain(kinds)` | §4.3 |
| `attach(callback, kinds)`, `detach(callback)` | §4.4 |
| `capture(fn, pc=None)`, `captured()`, `install_ir(trace, text)` | §5 |

### 4.3 Options at run time (LuaJIT `jit.opt.start`)

`opt("-sink", "+fold", "hotloop=10", "tracemax=5", "noinline", "-noinline")` takes any number
of switches, each a string, in both languages:

- `+pass` / `-pass` for the optimiser's passes (`fold`, `cse`, `abc`, `fwd`, `dse`:
  `OptFlags`), `-pass` turning one off;
- `knob` / `-knob` for the boolean triage knobs by their `X2_JIT_NO*` name without the prefix
  (`noside`, `noentry`, `nofast`, `noframeside`, `nosunkside`, `nonest`, `noinline`, `nosink`,
  `nopair`, `noelide`, `nostitch`, `nodirect`, `noreclink`, `nodeps`);
- `name=N` for the numbers: `hotloop`, `hotexit`, `tracemax`, `sidemax`, `skiptrace`,
  `fastmax`, `callgmax`, `short_nanos`, `ir_picos`, `maxmcode` (MiB).

A bad switch raises `ValueError` and changes nothing. The call returns the options as
`options()` does. Engine changes: `Options.knobs` and a new `Options.opt: OptFlags` become
`Cell`s; the recorder reads both at each recording start (`TraceRecorder` keeps no copy) and
builds its `Opt` with `Opt::with_flags`. `hotloop` and `hotexit` go through setters:
`VmThread::set_jit_hotloop` on the interpreter's config (`VmConfig` is otherwise read-only
after start; `hot::rearm` reads it each time a counter is armed, so loops tripped after the
call see the new threshold) and `Options.hotexit`, a `Cell`. Traces already installed keep
running: `flush()` first to re-record under the new switches, which is what an experiment
does.

`dump("ir,asm,bc,trace")` sets the print bits (`Options.dump`, a `Cell`) as `--jit-dump`
does; `dump("")` turns printing off. `retain("ir,asm")` keeps, per trace, the pre-assembly
`IrBuf` (and its `plain` form) and the `Listing` without printing them: `Trace::ir` and
`Trace::plain` are `OnceCell`s set by `Compiler::install`, `Trace::listing` is set already when
`Engine::wants_listings()`, which now also reads the retain bits. An `IrBuf` is a few KB; a
run that retains everything for hundreds of traces pays as `--jit-perf` does.

### 4.4 Events (LuaJIT `jit.attach`)

`Engine::dump_trace` is the one place every `[jit]` line passes. When any hook is attached or
`events()` was called once, each line also pushes an `Event` into the engine's bounded queue
(4096; an overflow drops the oldest and counts `dropped`). Kinds and fields:

| Kind | Fields |
|---|---|
| `start` | `code`, `pc`, `kind` (`loop`/`entry`/`side`), `parent` |
| `abort` | `code`, `pc`, `reason`, `penalty`, `blacklisted` |
| `install` | `trace`, `kind`, `code`, `pc`, `exits`, `bytes`, `link` |
| `exit` | `trace`, `exit`, `count` (a hot exit), `side_started` |
| `retire` | `trace`, `reason`, `permanent` |
| `flush` | `reason`, `traces` |
| `baseline` | `code`, `words`, `bytes`, `cost`, `saving`, `generic` |

`events()` drains the queue in order. `attach(callback, kinds="start,abort,install,exit,
retire,flush,baseline")` registers a callback that receives one event record at a time; the
engine never calls it. Delivery: pushing an event raises `Thread::POLL_INTROSPECT` (a new bit
above `TRACE_POLL_BITS`, so trace code does not leave for it) and `VmThread::service_poll`
drains the queue into the callbacks at the next poll or slow exit of the thread that
produced the events, with the deferral `service_poll` gives finalizers: not while a
recording is active (the callback's code would be recorded). A callback that raises
propagates from that poll like a signal handler's exception. Events dropped because the queue
overflowed are reported once as a `dropped` event.

## 5. Inline IR

The experiment: dump a trace's IR, hand-drop a guard, hoist a load, change a type, re-install
at the same anchor and measure, before writing the optimiser rule in Rust.

- `capture(fn, pc=None)` arms a capture at the loop header `pc` of `fn` (or `fn`'s entry) and
  trips it as `trip_loop` does. At the next recording from that anchor the backend
  (`Compiler::install`) stores the `Finished` recording (`ir`, `plain`, `link`, `loop_error`,
  `max_top`, `max_frames`, the number of roots) in the engine's capture slot and returns
  `Abort("captured")`, which the engine neither counts nor penalises (it is not an abort of
  the anchor; the anchor stays armed as before the trip). `captured()` returns the record as
  `{ir, plain, link, loop_error, max_top, max_frames}` and clears the slot; `None` when
  nothing was captured yet; an abort of the recording itself is reported as `{abort:
  reason}`. With `install=True` the recording is installed as well, as a normal trip's would
  be, and the record is a copy.
- `Trace.reinstall(text)` (also `install_ir(trace, text)`): parses `text` (`ir::parse`, its
  errors as `ValueError` with the line), checks every `KOBJ`/`KPTR`/`KVAL` constant against
  the original trace's roots and embedded pointers (a payload not among them is a
  `ValueError`: the text cannot name new heap objects), runs the structural checks the
  assembler relies on (operand references below their instruction, snapshot entries in the
  frame's extent, the last snapshot's shape for the link), then retires the live trace at the
  anchor and installs the new IR through `Compiler::install_ir` with a `TraceStart` rebuilt
  from the trace (`code`, `kind`, `anchor`, `pc`, `parent`; `base` and `latch` null, which
  installation does not read), the original roots, extent and link. The new root adopts the
  links of the retired one as any replacement does (jit.md §10.5 "Retired roots"). An
  assembler error is raised as `RuntimeError` with its reason and the old trace stays retired
  (its anchor records at the next trip). The result is the new `Trace`.
- Root traces in the first version. A side trace re-installs through
  `Engine::install_side_trace`, whose head needs the parent exit's state; it follows once the
  root path is in.
- A text that passes the checks can still be wrong (a guard dropped that the next instruction
  relied on): the result is a miscompile or a crash, and the crash handler names the trace
  and the exit it was heading for (ADR 0203). The documentation of `reinstall` says so; it is
  an experiment tool, not an API for programs.

```python
import _jit
_jit.retain("ir")
run()                                   # records trace 1
t = _jit.trace(1)
text = t.ir().replace("> int ADDOV", "int ADD", 1)   # drop one overflow check
t2 = t.reinstall(text)
print(_jit.trace(t2.id).info()["bytes"])
```

## 6. Inline bytecode (`_x2` / `x2:code`)

- `assemble(text)` reads the `--dump=bc` listing format back into a `CodeUnit`
  (`compiler::disasm::parse`, generic over `abi::OpInfo`'s roles as the writer is: `r1`, `K0`,
  `N'f'`, `U0 x`, `@name`, `#n`, `+C0`/`I0`/`T0`, `-> pc`, flag names), verifies it
  (`compiler::verify`) and loads it (`vm::code::load`): a code object. Nested code appears
  as the following `code` blocks of the same text, as the dump prints them, and `K0 = <code
  f>` names one; constants are Python literals in `repr` form (`None`, bools, ints, floats,
  strings, bytes, tuples, frozensets, slices), `spec{...}` for `MAKE_FUNCTION` specs. The
  `sites:` line declares the cache sites; `loops:` and the exception table lines are read as
  written. The round trip `assemble(dis(code))` gives a code object with the same words,
  tables and constant values (`to_unit` equality), tested over every unit of the compiled
  stdlib.
- `patch(code, edits)` with `edits = {pc: "IADDVV r1, r1, r4"}` rewrites single instructions
  of an existing code object: `to_unit`, each instruction parsed against the unit's own
  tables (same length in words, canonical opcodes only: quickened forms are the runtime's),
  verify, load. The result is a new code object; `patch(fn, edits)` also rebinds
  `fn.__code__`. The inline caches, hot counters and traces of the new code start cold.
- `function_of(code, globals=None)` makes a function from a code object with no free
  variables (`vm::function::new`), with the caller's globals by default: `types.FunctionType`
  for Python, and the JavaScript way to run assembled code, whose functions have no
  constructor from code.
- `site_state(code)` is the `adaptive=True` annotation as data: one record per site
  (`pc`, `kind`, `state`, `misses`, `respecs`, the quickened opcode name).

```js
import { assemble, functionOf, instructions } from "x2:code";
import { dis } from "py:_x2";
const code = assemble(dis(f).replace("MULVK r4, r2, K0", "IADDVV r4, r2, r2"));
const g = functionOf(code);
```

## 7. Counters (`_x2` / `x2:code`)

- `instructions()` and `cycles()` return the running counts or `None`/`null`.
  `counters()` returns the [stable set of fields](../contracts/builtins.md#bytecode-assembly-and-counters-adr-0204),
  with an unavailable reading represented as `None`/`null`. `available` lists the readable
  counter keys in the current snapshot, using snake_case in Python and camelCase in
  JavaScript. It excludes `scope` and `available` itself.
- Linux (`scope: "thread"`): open each `perf_event_open` event lazily for the caller
  (`pid = 0`, inherited by its subsequently created descendants). Read unscaled hardware
  instructions, cycles, branches, branch misses, cache references and misses, and software
  page faults and context switches. Kernel switches need kernel perf permission; failures
  (including those from `perf_event_paranoid`) leave that event unavailable. User/system
  CPU time comes from `getrusage(RUSAGE_THREAD)`.
- macOS (`scope: "task"`): query `proc_pid_rusage` of this process, newest accepted flavor
  through V6, and `getrusage(RUSAGE_SELF)` for faults and switches. The task covers all
  threads, user and kernel. Besides instructions and cycles, the report includes page-ins,
  energy, and later-flavor counters such as performance-core instructions and cycles when
  supplied by the kernel. Exclude flags, gauges, and resettable interval peaks.
- Windows (`scope: "task"`): `QueryProcessCycleTime`, `GetProcessTimes` and
  `K32GetProcessMemoryInfo` supply the process cycles, CPU times, fault count and memory
  peaks. `QueryThreadCycleTime` and `GetThreadTimes` supply explicit `thread_*` counts.
  Windows does not supply a retired-instruction count through these APIs. Hosts without a
  backend return all counters unavailable and a null scope.
- `measure(fn, n1=200_000, n2=1_200_000, *args)` first calls `fn(n1, *args)` unmeasured,
  so first-call start-up and compilation happen in the warm-up. It then measures
  `fn(n1, *args)` and `fn(n2, *args)` and returns `(c2 - c1) / (n2 - n1)` instructions
  per iteration, including the loop's increment and compare. `measure_by(counter, fn,
  n1=200_000, n2=1_200_000, *args)` (JS `measureBy`) uses a named counter and otherwise
  works the same way. The script chooses the tier with CLI flags or JIT controls:
  `_jit.off(fn)` keeps `fn` out of traces and `compile_baseline(fn)` puts it in the
  baseline tier, but an interpreter number needs a `--baseline=off` run, since a baseline
  tier compiles a hot loop where it runs and `drop_baseline(fn)` lasts only until then.
  The measured calls
  are native and carry no wrapper frames.

```python
from _x2 import counters, measure, measure_by
import _jit
def body(n):
    t = 0
    for i in range(n):
        t += i & 7
    return t
if "instructions" in counters()["available"]:
    print(measure(body))                # default tiers
    _jit.opt("-abc"); _jit.flush()
    print(measure(body))
if "cycles" in counters()["available"]:
    print(measure_by("cycles", body))
```

## 8. Rules

- **No decision reads the module.** Retained IR and listings, the event queue, the capture
  slot and the counters are written by the engine and read by scripts only. Options changed by
  `opt` are options.
- **No engine call-back.** Callbacks run from `service_poll`, between instructions, never
  inside a trip, a recording, an install or a flush.
- **Handles are ids.** A `Trace` holds `(id, generation)`; the engine is asked each time. No
  `Rc<Trace>` crosses into a guest object.
- **Natives never panic.** Every `RefCell` of the engine is `try_borrow`ed; a failure is
  `RuntimeError: engine busy`.
- **GC.** Report builders allocate through `rt` with the engine state unborrowed, in the order
  G1–G4 require (objects-api.md §6); bytes of machine code are copied out before any
  allocation. The `Trace` payload has no GC edge.
- **Threads.** The engine belongs to the interpreter; the GIL serialises the module's calls.
  Events are delivered on the thread that produced them. The Linux counters are per thread.
- **Reinstall and patch are experiments.** Their documentation says a malformed input can
  miscompile or crash; the crash report names the code.

## 9. Names elsewhere

| x2 | LuaJIT | V8 (`--allow-natives-syntax`) | JSC `$vm` / `bun:jsc` |
|---|---|---|---|
| `trace(id).info()`, `.exits()`, `.ir()`, `.mcode()` | `jit.util.traceinfo`, `tracesnap`, `traceir`, `tracemc` | | |
| `opt("-sink", "hotloop=10")` | `jit.opt.start` | `--no-turbo-*` flags (start-up only) | `JSC_*` options (start-up only) |
| `attach(cb, kinds)`, `events()` | `jit.attach(cb, "trace"/"texit")` | `--trace-opt --trace-deopt` | `JSC_verboseOSR` |
| `on(fn)`, `off(fn)` | `jit.on(f)`, `jit.off(f)` | `%NeverOptimizeFunction` | `noFTL` |
| `trip(fn)` | | `%OptimizeFunctionOnNextCall` | `optimizeNextInvocation` |
| `flush(fn)` | `jit.flush(f)` | `%DeoptimizeFunction` | |
| `tier(fn)`, `tier_here()` | `jit.status()` | `%GetOptimizationStatus`, `%ActiveTierIs*`, `%IsBeingInterpreted` | `$vm.dfgTrue`, `$vm.ftlTrue`, `$vm.baselineJITTrue` |
| `compile_baseline(fn)` | | `%CompileBaseline` | |
| `baseline(fn)`, `trace.render()` | `jit.dump` (`-jdump`) | `%DisassembleFunction`, `--print-opt-code` | `JSC_dumpDisassembly` |
| `dis(fn)`, `assemble`, `patch` | `jit.util.funcbc`, `funck` | `--print-bytecode` | `$vm.dumpBytecodeFor` |
| `instructions()`, `measure()` | | | |
| `stats()` | `jit.util.traceinfo` totals | | `numberOfDFGCompiles`, `totalCompileTime` |

Probes without a JIT counterpart here (`%HaveSameMap`, `%HasFastProperties`, `$vm.shapeOf`,
`$vm.indexingMode`, `%DebugPrint`, `$vm.breakpoint`) are a later slice: `same_layout`,
`layout(obj)`, `storage(list)`, `describe(obj)` (`jscDescribe` exists), `breakpoint()` as a
non-fatal crash report.

## 10. Slices

| Slice | Contents | Touches |
|---|---|---|
| 1 | Binding builders and `IntoReturn` for containers; `internal:` registry and `x2:` package; `_jit`/`x2:jit` reading (§4.1), control (§4.2), options (§4.3), events (§4.4); `_x2`/`x2:code` counters (§7); ADR 0204; jit.md §10.9; builtins.md entries | `vm/src/binding.rs`, `js_runtime/{mod,resolve}.rs`, `build_tslib.rs`, `abi/src/thread.rs` (poll bit), `vm/src/state.rs` (poll service), `jit/src/{engine,compile,trace,record/mod,opt/mod}.rs`, new `jit/src/introspect/`, `pal/src/counters.rs`, `x2_introspect.rs`, `lib/ts/x2/{jit,code}.ts` |
| 2 | Inline IR (§5): retain, capture, `reinstall` for root traces | `jit/src/{engine,compile}.rs`, `introspect/` |
| 3 | Inline bytecode (§6): the listing reader, `assemble`, `patch`, `function_of`, `site_state` | new `compiler/src/disasm/parse.rs`, `x2_introspect.rs`, `vm/src/code/unit.rs` |
| later | side-trace reinstall; `steps(fn, n)` over `cli::steps`' tracer for one call; `asm(text)` and `native(bytes, sig)` (typed native calls, ADR 0184); the object probes of §9 | |

Tests with slice 1: `crates/cli/tests/jit_introspect.rs` runs one script per language under
`--jit=on`: handles and `info()` agree with `--jit-dump=trace` of the same run (`events()`
reproduces the stderr lines in order), `exits()` counts grow with the loop, `render()` equals
the `--jit-dump=asm` listing, `opt("-fold")` changes the captured IR, `measure` of an empty
loop in each tier matches `cargo x ops loop` within a few instructions, every function raises
cleanly without an engine. Slice 2 adds the round trip `reinstall(ir())` (same output, same
instruction count), slice 3 the `assemble(dis(code))` property over the compiled stdlib and a
`patch` that changes one instruction's result.
