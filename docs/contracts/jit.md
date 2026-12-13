# JIT readiness: hot counters, dispatch modes, recorder, guards, snapshots, exits

§1–§9 compile no machine code. They fix what a trace
compiler reads and relies on, and the three runtime pieces it needs: hot counters,
the recording dispatch table, and the per-thread dispatch modes (step, record, trace) they
share with `sys.settrace`. Code: `crates/vm/src/{hot,record,dispatch,state,slow,code}.rs`,
`crates/cli`. Background: [jit-room.md](jit-room.md) (the properties a JIT relies on), [vm.md](vm.md)
(D1–D8, frames), [codegen.md](codegen.md) §1.3 (`loops`, live tops, live sets),
[caches.md](caches.md) (sites and guards).

## 1. What a trace compiler reads

| Input | Where | Use |
|---|---|---|
| Canonical bytecode | `Code::canon()` (never quickened) | the IR is built from canonical opcodes; the opcode table's roles (`Op::info`) give every register read and write |
| Execution copy | `Code::words()`, `Code::at(pc)` | the quickened form in place = the type profile of the site; `J*` entries are installed here (§7) |
| Loop headers | `Code::loops()` (codegen.md §1.3: exactly the targets of backward jumps) | trace anchors; one hot counter each (§2) |
| Live sets | `compiler::live_sets(&impl LiveCode)` (codegen.md §1.3.2), row = live on entry; `loop_headers()` | what an exit snapshot must materialise; `vm::code::Code::live_sets()` computes them over the code's `canon()`, `exceptions()`, `loops()` and `consts()` once and keeps them with the code (every recording that starts in or inlines the code reads them: recomputing them per recording was 46 M of the 148 M instructions the JIT added to `import asyncio`) |
| Live tops | `Code::live_top(pc)` (one per word) | the cheap upper bound the collector and the recorder's snapshots use |
| Inline caches | `kblock_header(kbase)` → five site arrays (caches.md) | guard values (`type_version`, `keys_version`, `Function.version`) and cached objects/slots |
| Exception table | `Code::exceptions()`, `handler_at(pc)` | a guard failure inside a `try` exits to the interpreter at the instruction, which then raises normally |
| Positions | `Code::location(pc)` | tracebacks of exceptions raised after an exit are the interpreter's own |

## 2. Hot counters (`vm::hot`)

**Table.** The function-entry counter is a field of the K-block header (`Code::entry_counter()`,
`code::entry_counter_at(kbase)`). Every code object owns `hot[]` (`Code::hot()`): `P` loop
slots. `P` is a power of two and the smallest under which the code's loop-header
word offsets are distinct modulo `P` (`hot::loop_slots`), so every header has its own exact
counter. The header at execution-copy address `pc` uses slot `(pc.addr() >> 2) & (P - 1)`
(`Code::loop_counter(offset)`); the base address shifts every header by the same amount, so
distinctness holds. Two K-block header words give handlers the counters without a search:

```text
kbase[-8]  hot_mask: u32 (P - 1) | hot_entry: u16 (entry counter) | hot_armed_mib: u16
kbase[-7]  hot: *mut u16        first loop slot
kbase[-6]  code   kbase[-5..-1]  attr, global, call, item, iter sites (unchanged)
```

**Counting.** Counters count down from the threshold. A tick is `left = *c; *c = left - 1;
tripped = left == 1`. On a trip the counter is re-armed with the threshold (`hot::rearm`).

- Backward edges: `slow::poll_after!` (every taken backward jump: `JMP`, `branch!` in
  `BR_*`, `ITER_NEXT*`, …) ticks the header's slot (`hot::tick_loop(kbase, st.pc)`) and tests
  `(th.poll != 0) | tripped` with **one** branch. Taken, the fast variant publishes `pc`/`base`
  and leaves with `slow::POLL_AFTER`; the out-of-line continuation (`poll_then_next` in the
  threaded driver, `poll_spilled` in `match`) calls `hot::service(th, next_pc)`, which re-arms
  and trips zeroed counters first, then services the poll bits. Generic variants call
  `hot::service` through `slow!`.
- Function entry: `hot::count_entry!(st, o)` as the last statement of `ENTER` (F3), after its
  effects; same exit protocol.

**Trips.** `VmThread::hot_trips() -> (loop, entry)` counts them. Under `--record` a loop trip
starts recording that loop (§5) unless a recording or a tracing function is active or the loop
was recorded before; an entry trip writes `hot function NAME (FILE:LINE)` once per code object.

**Flags** (`VmConfig`): `--hot-loop=N` (`hot_loop`, default 1000), `--hot-func=N`
(`hot_func`, default 3000), N in 1..=65535; `--no-hot` (`hot = false`): counters still tick
(they are in the handler code) but re-arm at 65535 and never trip.

**Counter-free build.** With `--cfg x2_no_hot` (`RUSTFLAGS="--cfg x2_no_hot"`), `hot::tick_loop`
and `hot::tick_entry` are constant `false`, so `poll_after!` and `count_entry!` compile to the
handlers they are without hot counters: no counter code, nothing trips (`hot_trips()` stays
`(0, 0)`), and `VmThread::new` refuses `--record` with `StartError::NoHotCounters` (`x2:
--record needs hot counters, but this x2 was built without them …`, exit status 1).
`hot::COUNTERS` tells which build is running. The workspace declares the cfg
(`unexpected_cfgs` `check-cfg = ['cfg(x2_no_hot)']`); the `hot` and `record` test targets are
compiled out in that build.

**Cost** (≤ 2 % on the suite). Per taken backward jump the fast handler adds two loads
from the K-block header (the cache line `kbase[-6..-1]` already lives in), one `and` with a
shifted register, a 16-bit load, subtract and store, and a compare folded into the existing
poll branch: about seven instructions, **no new branch, no call, no stack frame**. Per `ENTER`:
a load, a 16-bit load/subtract/store and one predictable branch. The counter's store-to-load
chain is loop-carried but off the loop's own dependency chain. Expected: within noise on every
kernel whose loop iteration runs more than ~30 instructions (all but `count_loop`, whose
iteration is three instructions and may lose a few percent); the suite geomean moves well under
2 %.

**Measuring the cost** (`cargo x gate 9` does this): build the counter-free binary
into its own target directory, then count the instructions both binaries retire on the whole
suite, one run per kernel (a count reproduces within about 0.5 %, enough for the 20-kernel
geomean to resolve 2 %), and require the default build's geomean to be at most 1/0.98 of the
counter-free build's:

```sh
RUSTFLAGS="--cfg x2_no_hot" CARGO_TARGET_DIR=target/no-hot cargo build --release -p cli
cargo x bench --impls=x2,x2-no-hot --tag=gate9 --metric=instructions --require-geomean-within=x2-no-hot:0.02
```

`bench.py` prints `geomean speed of x2 relative to x2-no-hot: xR` and the per-kernel times
of both. Check the handlers'
assembly: `cargo x asm vm threaded::JMP`, `cargo x asm vm threaded::BR_CMP_VV`,
`cargo x asm vm threaded::ITER_NEXT_RANGE`, `cargo x asm vm threaded::ITER_NEXT_LIST`,
`cargo x asm vm threaded::ENTER` (no `bl`, no stack adjustment on the counting path; one
conditional branch to the `POLL_AFTER` tail).

## 3. Dispatch modes (D6)

The thread owns a copy of its dispatch table (`VmThread::table`) and the key of the `match`
driver's instantiation (`VmThread::match_key`). `VmThread::refresh_dispatch()` derives both
from the thread's modes, in this priority:

| Mode | Threaded table | `run_match` instantiation |
|---|---|---|
| tracing active (`trace.active()`) | `TRACING` | step (`<true, PLAIN>` / `<true, DEOPT>`) |
| recording a loop (`--record`) | `RECORDING` | `<step_reenter, RECORD>` |
| `--step-reenter` | `STEPPING` | `<true, PLAIN|DEOPT>` |
| `--cache-stats` | `COUNTING` | `<false, COUNT>` |
| `--deopt-stress` | `STRESS` | `<false, DEOPT>` |
| plain | `THREADED` | `<false, PLAIN>` |

Normal handlers never test a flag. A threaded handler picks up a changed table at its next
dispatch (the table is rewritten in place, LuaJIT's `lj_dispatch_update`). A running
`run_match` instance re-checks the key only after its out-of-line steps (generic-first
opcodes, bails, polls and trips, raises: the only places Rust code that changes modes can run)
and leaves with `STEP_EXIT` at the boundary when it changed; `dispatch::execute` re-enters
with the wanted instantiation.

**Tracing hook (for `sys.settrace`/`setprofile`/`sys.monitoring`, `vm::trace`).**
`VmThread::trace: trace::TraceState` (owned by `vm::trace`); after changing it, `trace` calls
`VmThread::set_tracing(on)` (aborts an active recording when switching on, then
`refresh_dispatch`). While `trace.active()`, `execute` runs every instruction alone: it
publishes `th.pc`/`th.base`, calls
`trace::before_instruction(th, pc, base) -> trace::Step` and then

- `Step::Run(p)`: runs the one instruction at `p` (same frame) through its `STEPPING` handler
  (threaded) or the step `match` instantiation, which publish the next boundary;
- `Step::Raise`: unwinds the pending exception from `(pc, base)` like a raise there.

`TRACING`'s entries only publish the instruction and leave, so a threaded driver running when
tracing switches on stops at the next boundary before running anything. Call, return and
raise events are `trace`'s own hooks in the frame and unwinder code.

## 4. Guards: interpreter data a trace reuses

| Guard | Data | Set by |
|---|---|---|
| value kind | `Value` tag (`Kind`): `int` (47-bit immediate), `float` (untagged), `bool`, `None`, exact `str`/`list`/`dict`/`tuple`/`bigint`/`function` | one compare of the tag bits |
| other heap types | `type(v)` identity and `Type.version` | `typeops` bumps the version on any MRO/namespace change |
| attribute sites | `AttrCache.type_version`, `aux_version`, `index`, `cached` | quickening (caches.md §3) |
| globals/builtins | `GlobalCache.globals_version` / `builtins_version` = `Dict.keys_version`, `slot` | `LOAD_GLOBAL_CACHED`; the value is re-loaded from `slot` |
| callee | `CallCache.version` = `Function.version` (0 never matches), `class_version` | `CALL_*_EXACT`, class calls |
| item/iterator forms | the quickened form's own operand checks (`GET_ITEM_LIST_INT`: exact list, int, bounds; `ITER_NEXT_RANGE`: the iterator's type) | the form in place |
| int arithmetic | overflow out of the 47-bit immediate range | result check (the interpreter's own slow path) |
| branches | the observed direction of `BR_*`, `ITER_NEXT*` | the trace follows one direction; the other is a side exit |

Side caches double as type profiles: a site still in its canonical form after warm-up is
megamorphic or unprofitable, and a trace calls the generic slow path there.

## 5. The recorder (`vm::record`, `--record[=FILE]`)

**Start.** `--record` turns the tracing JIT off on the command line (`--jit=on` included), so
loops trip at `--hot-loop`. A loop trip under `--record` (no tracing, no recording active, loop not
recorded before) creates the trace and calls `refresh_dispatch`, which installs `RECORDING` (threaded)
or the record `match` instantiation. The recording starts at the loop header, the instruction
the tripping back edge (the *latch*) jumped to.

**Per instruction.** Each recording entry calls `record::before(&st)` (log the canonical
instruction, operand types, site state, pre-execution guards, snapshot), runs the **generic**
variant of the byte in place (so quickening, misses and despecialisation happen as usual),
calls `record::after(&st, ctl)` (outcome: written types, branch direction), then settles and
dispatches. The recorder allocates nothing on the GC heap and runs no Python.

**Termination** (LuaJIT's rules):

| Event | Result |
|---|---|
| control reaches the header again in the loop's frame | `end loop closed` |
| an instruction raised (`Ctl::Raise`) | `abort exception` |
| the loop's frame returned or yielded (`th.depth` below the loop's) | `abort loop frame left` |
| an instruction of the loop's frame outside `[header, latch]` | `abort left the loop` |
| a backward jump, in any frame, to anything but the header | `abort inner loop` |
| more than `MAX_DEPTH` = 3 nested Python calls below the loop's frame | `abort call depth` |
| `MAX_INSTRUCTIONS` = 1000 instructions | `abort trace too long` |
| Python code running under a nested driver (native code between, e.g. `sorted(key=f)`) | `abort nested driver` |
| tracing switched on | `abort tracing started` |

Each loop is recorded at most once per thread (completed or aborted). Ending restores the
dispatch state.

**Output format** (`record::FORMAT_LINE` first, then one block per trace, in completion order;
lines are LF-terminated; everything is deterministic for a given binary and program):

```text
# x2 trace recording v1
hot function QUALNAME (FILE:FIRSTLINE)
trace N start QUALNAME (FILE:FIRSTLINE) loop pc HEADER-LATCH line LINE
  -- dD QUALNAME (FILE:FIRSTLINE)                  frame marker, when the frame changes
  IIII dD pc PC OPNAME OPERANDS [FORM] {SITE}       one per instruction
        in rR:TYPE ...                              registers read, observed before running
        out rR:TYPE ...                             registers written (same frame only)
        guard GUARD                                 zero or more
        snapshot pc PC REGS [| ret pc PC REGS]...   when the instruction has guards
trace N end loop closed: I instructions, G guards, E exits
trace N abort REASON: I instructions, G guards, E exits
                                                    (blank line)
```

- `IIII` is the instruction's index in the trace (4 digits), `dD` the call depth below the
  loop's frame, `PC` the word offset of the instruction's first word (the `WIDE` prefix).
- `OPNAME` is canonical; an instruction without operands prints none (no trailing space).
  A `NOP` is a statement's line marker (codegen.md §2.0): it has no guard and a trace
  compiler drops it. `OPERANDS` by role: `rN` register; `rA-rB` window (calls:
  `rCALLEE-rLAST(call rB)`, callee at `B-2`); `K[i]=CONST` (ints, floats, `True`/`False`/`None`
  and strings by value, others `<TYPE>`); `'name'`; `cellN`; `attr#i` / `global#i` / `call#i`
  / `item#i` / `iter#i` sites; immediates, counts and flags in decimal; `->PC` jump targets
  (absolute word offsets).
- `[FORM]`: the quickened form in place when it differs from the canonical opcode.
- `{SITE}`: per site `KIND#i ['name'] STATE`, `STATE` the form in place or `generic`.
- `TYPE`: `int`, `float`, `bool`, `None`, `str`, `list`, `dict`, `tuple`, `bigint`,
  `function`, `unbound`, `noself`, `ellipsis`, `notimplemented`, `special`, or
  `TYPENAME@vVERSION` for every other heap object.
- Guards, in this order: site guards of quickened forms (`site attr#i type_version=V
  [aux_version=A]`, `site global#i globals keys_version=V [builtins keys_version=W]`, `site
  call#i callee version=V [class version=W]`, `site item#i form FORM`, `site iter#i form
  FORM`); type guards `rR is TYPE` for every read whose type the trace does not know yet
  (stored values, returned values, identity comparisons and call arguments pass through
  unguarded; the callee of a call is guarded); after running, `no int overflow` (int results
  of `+ - * // ** <<` and unary `-`), `divisor nonzero` (`/ // %`), and `branch taken|not
  taken (exit: pc OTHER)` for conditional branches.
- Known types: a guard establishes its register's type; constants, `MOVE` of a known
  register, `not`/`is`/`is not`, and arithmetic or comparisons on `int`/`float`/`bool`
  operands with an `int`/`float`/`bool` result produce known types; any other write forgets.
- `snapshot`: the exit state of a guard failure at this instruction (§6): `pc PC` and the live
  registers `r0-r{live_top(PC)-1}` of the instruction's frame, then for each caller up to the
  loop's frame `ret pc PC r0-r{…}` (the PC the caller resumes at and its live registers).

Example (`a_small_loop_records_the_documented_text` in `crates/vm/tests/record.rs`):

```text
# x2 trace recording v1
trace 1 start f (<test>:1) loop pc 4-6 line 5
  -- d0 f (<test>:1)
  0000 d0 pc 4 IADDVV r1, r1, r2
        in r1:int r2:int
        out r1:int
        guard r1 is int
        guard r2 is int
        guard no int overflow
        snapshot pc 4 r0-r2
  0001 d0 pc 5 IADDVK r2, r2, K[0]=1 [IADDVK_ONE]
        in r2:int
        out r2:int
        guard no int overflow
        snapshot pc 5 r0-r2
  0002 d0 pc 6 BR_CMP_VV r2, r0, 2, ->4
        in r2:int r0:int
        guard r0 is int
        guard branch taken (exit: pc 8)
        snapshot pc 6 r0-r2
trace 1 end loop closed: 3 instructions, 6 guards, 3 exits
```

**Outputs.** `VmConfig.record`: `Record::Stderr` (`--record`), `Record::File` (`--record=FILE`;
the command line calls `VmThread::set_record_file(path)` after start-up, which creates the
file), `Record::Buffer` (tests: `VmThread::take_recording()`).

## 6. Snapshots and exits

An exit is "resume the interpreter at an instruction boundary": the complete interpreter
state there is `(pc, BASE, frame slots, heap)` (D7), and `--step-reenter` proves on the whole
corpus that leaving and re-entering the driver at **every** boundary is exact (jit-room.md item 2).
A side exit therefore:

1. writes back the snapshot's registers into the frame slots (`BASE + r`), for the exiting
   frame and every inlined caller frame (their headers — `CallerBase`, `FrameRet`, func,
   `FrameInfo` — are written as the interpreter's call handlers would: F2, F4);
2. sets `th.depth` to the depth of the exiting frame;
3. publishes `th.pc` = the guarded instruction's first word and `th.base` = its frame, and
   enters `dispatch::execute(th, pc, base)` (or returns `STEP_EXIT` to a driver that called
   the trace).

Guards run before an instruction's visible effects (the same rule as D8's bail), so the exit
PC is the guarded instruction itself and the interpreter re-executes it: a branch guard exits
to the branch, which takes the other direction. Registers outside the live set need not be
written: the collector and every reader respect live tops (codegen.md §1.3.1), and the live
sets (§1.3.2) are exact per instruction. Fixed slots `0..nlocals` are always live
(introspection reads them).

An exit's `ExitSnapshot::typed` lists the loop-frame slots the trace loaded with a type check
and whose boxed values the exit writes back with that type (empty when the trace calls
Python): a side trace grown from the exit reads them without checking the type again
(jit-ir.md §5.9).

Exceptions inside traced code: a guard that cannot hold (e.g. a type guard before a raising
operation) exits; the interpreter raises at the right PC with the right traceback. Compiled
code itself never unwinds: slow paths return `ERR` (D3), and the trace exits to the PC whose
exception-table entry handles it.

## 7. `J*` entry opcodes (bytes 0xe0–0xef)

Reserved (`abi::JIT_OPCODES`); no `Op` uses them. 0xef is taken by the lazy entry
(`code::LAZY_ENTRY`, vm.md §11.1): the opcode byte of word 0 of an execution copy until the
code first runs, handled by every table's reserved-byte entry. Two bytes are anchors
(`vm::jit_api`, §10.2): `JLOOP` = 0xe0 over a loop header, `JENTER` = 0xe1 over `ENTER`;
0xe2–0xee stay free. A compiled trace is entered by rewriting the **opcode byte** of its
anchor in the execution copy (never `canon`); the operands stay canonical, the replaced byte
(the *saved byte*, possibly a quickened form) is kept by the engine, and unpatching restores
it. Quickening reads the saved byte through `quicken::current_op` and a rewrite of an
anchored instruction updates the saved byte instead of the word (`JitEngine::set_saved_byte`),
so the anchor survives. The canonical copy, the verifier, the disassembler and serialised
code never see anchors. A loop whose header is an `UNPACK` of the iteration item restarts one
word later (`ITER_NEXT` fuses the `UNPACK` and jumps past it), so that word is the loop's anchor.
`patch_anchor` refuses code that has not run yet (its word 0 is still
the lazy byte), `WIDE`-prefixed instructions and `YIELD`/`SEND` (their bodies read their own
word). Those three never become anchors (`jit_api::anchor_refused`), so a root start there is
blacklisted at its trip without recording, which could only fail at install (a module body
or function of more than 256 registers has `WIDE` loop headers).

## 8. Slow paths, addresses, platform

- **C ABI** (D3): every slow path is `#[cold] #[inline(never)] unsafe extern "C" fn(th: *mut
  Thread, …) -> u64` with `Value` bits in and out and `ERR` for a pending exception; a trace
  calls them directly after publishing `th.pc`/`th.base` (D2).
- **Stable addresses**: the heap does not move objects and the value stack never moves, so
  traces may embed object addresses (types, functions, dicts, constants) and slot addresses,
  provided the trace registers the embedded objects as roots (or holds them through its code
  object, which traces its caches).
- **Thread layout**: `abi::Thread` is `#[repr(C)]`, hottest fields first; `th.poll` is the
  safepoint word a trace's loop must test on each iteration (D5), with the hot counters no
  longer needed inside compiled code.
- **macOS / arm64**: executable memory needs `mmap(MAP_JIT)` and
  `pthread_jit_write_protect_np(0/1)` around writes (per thread), plus
  `sys_icache_invalidate` after writing code; the hardened runtime needs the
  `com.apple.security.cs.allow-jit` entitlement.

## 9. Commands

```sh
cargo test -p vm --test hot --test record                 # counters and recorder
cargo x corpus --step-reenter --driver=threaded           # jit-room.md item 2 still green (interp mode)
cargo x corpus --step-reenter --driver=match
RUSTFLAGS="--cfg x2_no_hot" CARGO_TARGET_DIR=target/no-hot cargo build --release -p cli
cargo x bench --impls=nojit,x2-no-hot --tag=gate9 --metric=instructions \
  --require-geomean-within=x2-no-hot:0.02               # counter cost <= 2 %
cargo x gate 9                                            # all of the above, plus the sections check
```

## 10. JIT runtime (`vm::jit_api`, `jit::{engine, entry, exit, mcode, trace}`)

The IR, snapshot and register contract the runtime implements is
[jit-ir.md](jit-ir.md) §7; this section is the interpreter side and the runtime's own rules.
Design record: [ADR 0060](../adr/0060-jit-runtime-engine-anchors-exits.md).

### 10.1 The engine interface

`vm` cannot depend on `jit`, so an interpreter owns its engine as a `Box<dyn JitEngine>` held as a
raw pointer (`VmThread::set_jit_engine`, `jit_engine_ptr`; freed and flushed in `Drop`).
Methods take `&self` because an engine is re-entered: a trace can run Python (`CALLG`) that
reaches another anchor or trip while the outer `enter` is on the native stack; engines keep
state in `Cell`/`RefCell` and never hold a borrow across Python or a trace entry.

| Method | Called by |
|---|---|
| `loop_trip(vm, code, header, latch, base)` | `hot::service`, after re-arming, unless `--record` |
| `entry_trip(vm, code, base)` | same, for function-entry counters |
| `enter(th, pc, base) -> word` | an anchor byte (§10.2) |
| `saved_byte(pc)`, `set_saved_byte(pc, byte)` | anchors, `quicken::current_op` / `rewrite` |
| `record_sink()` | `refresh_dispatch` (recording state while `Some`), `record::before/after` |
| `inhibit(vm)`, `resume(vm)` | `set_tracing` on/off, and `set_jit_engine` while tracing |
| `report_roots(roots)` | the collector's root scan (`VmRoots::report`) |
| `sweep_weak(liveness)` | the collector's weak sweep (`VmRoots::sweep_weak`) |
| `flush(vm)` | engine drop / replacement, and the engine itself |

In an explicit major collection (`gc.collect()`, which brackets its collection with
`suppress_collection_notifications`), traces hold their embedded constants weakly, as CPython's
version guards hold nothing: `report_roots` leaves them out while no trace runs and no recording is
under way, and `sweep_weak` flushes every trace when one of them died (the code is freed at
once: nothing runs it), so an explicit `gc.collect()` sees no JIT-private strong roots. Automatic
collections report them strongly (a flush there could cost an allocating program its traces
again and again). Once a minor has promoted a trace's embedded constants, later minors need
not revisit that immutable slice. Majors still report strong constants both at the start and
at the final rescan, including traces installed mid-cycle. After
`WEAK_FLUSH_MAX` (32) such flushes, constants are held strongly for the rest of the run, so a
program whose traced objects keep dying keeps its traces. The code objects traces start in
stay strong.

`record::before/after` dispatch through `RecordSink`: the `--record` text recorder
(`TextSink`) while it records, else the engine's sink. `--record` output is unchanged. The
engine calls `VmThread::jit_recording_changed` when its sink appears or disappears.

Without an engine (`--jit=off --baseline=off`; the command line's default is both on,
`vm::program::TIERS_BY_DEFAULT`) none of this runs: no handler reads the engine,
and anchor bytes never exist. The threshold of loops is `--jit-hotloop` (default 56) with
`--jit`. For a JavaScript/TypeScript CLI target running both tiers (`--jit=on --baseline=on`),
the defaults are 256 back edges before tracing a loop, 512 calls before installing a baseline
floor and 12000 calls before recording an entry (`VmConfig::warm_up_for`; explicit
`--jit-hotloop`, `--hot-func` and `--baseline-hotfunc` win). `_x2.run_js_main`, which runs a
JavaScript main inside a Python process (the micro benchmark worker), applies the same
thresholds from then on, so a program measured there warms up as `x2 FILE` runs it. A few
dozen loop iterations or a few hundred calls during startup rarely repay optimizing a new
path. Hot counters never decay, so in such a
target a trip also has to come soon enough: a JavaScript anchor (a loop, an entry past its
baseline warm-up, a stitch, an exit's hot count) starts a recording only when the heap
allocated at most `TRIP_WINDOW_BYTES` (16 MiB; `X2_JIT_TRIP_WINDOW=N` bytes, `0` off; an
entry's window is as many times wider as its count is longer than a loop's, so both need the
same rate of events per byte) since the count started; otherwise it is armed again with its threshold (`--jit-dump=trace`: `slow
trip at pc P`, `slow hot exit E of trace T`). Each count so refused widens the anchor's or
exit's next window by at least one doubling, and by as many more as make it hold a quarter
more than the refused count's spread, up to `TRIP_WINDOW_STEP` (2) doublings per refusal and
`TRIP_WINDOW_DOUBLINGS` (6) in all: code that keeps coming back
counts at a steady rate, however much the program allocates between its passes (the marked
lexer allocates 0.7 MB per 2.5 KB document; its exits taken four to eight times per document
were refused for good, 318 exits per document resuming in the interpreter). A count starts at the anchor's last trip, a
stitch's arming, a side exit's trace install, or, for a loop's or entry's first count, where
the code's counters were armed (`KBlockHeader::hot_armed_mib`, §2: the MiB allocated, modulo
2^16, when its block was built; 0 for Python code, which is never paced, so preparing it
skips the heap's exact allocation count). Code that runs a few dozen times per
user action of a long-running application thus records late, if ever: only once its
refused counts widened its window past the allocation of the counts it takes (an interactive
application installed 90 traces per turn at its eighth turn without the window). Not under `--jit-stress`, not without the
baseline tier, not for Python code. Explicit `--jit-hotloop`,
`--baseline-hotfunc` and `--hot-func` take precedence independently. `--jit-stress` makes both
trace thresholds 2. A `--jit-stress` run is reproducible: its coin
uses the engine's seeded generator (`--deopt-seed`, or `X2_JIT_STRESS_SEED`; `--jit-dump=trace`
prints `stress seed N`); no engine rule reads a clock (§10.5 "Determinism"): the trip window's
clock is the bytes the program allocated.

### 10.2 Anchors

Every threaded table has entries for `JLOOP` and `JENTER`; the `match` driver reaches them
through the reserved-byte body (`dispatch::anchor_body`).

| Dispatch state | Anchor does |
|---|---|
| `THREADED`, `COUNTING`, `match` plain/count | enter the trace |
| `STRESS`, `match` deopt (`--deopt-stress`) | enter on the deopt coin, else the saved instruction |
| `STEPPING`, `RECORDING`, `match` step/record | the saved instruction (never enter) |
| `TRACING` | leaves before the instruction; the step runs the saved instruction |

The anchor publishes `(th.pc, th.base)` = (anchor, frame) and calls `enter`. Exit words:
`NOT_ENTERED` (declined: the saved instruction runs with operands unchanged),
`EXIT_CONTINUE` (= `STEP_EXIT`: the anchor continues at the published boundary inside the
driver, through the thread's table, which is switched in place, or the `match` driver's
key check), `EXIT_RAISE` (an exception is pending at the published
`th.pc`; the handler unwinds from there), `EXIT_JOB_ENDED` (only to
`generator::run_job_traces`: a job-ending tail, §15.1), or any other word (a driver exit word: returned
value bits or `ERR`). `--step-reenter` therefore never enters traces, and `sys.settrace`
inhibits entries and recording while active. `jit_api::x2_jit_step(th, pc, base)` runs one
instruction with the step machinery (a trace's `CALLG` fallback).

### 10.3 Machine-code memory (`jit::mcode`)

One `McodeArea` per engine, mapped at the first install, at most 128 MiB (`--jit-maxmcode`,
default 32 MiB) so every internal branch reaches. Allocation runs downward from the top:
`reserve` opens the free space writable, the assembler writes the trace ending at `hi`,
`commit(start)` flushes the instruction cache, makes it executable and moves the top to
`start` rounded down to 16. `abort` (or drop) changes nothing. `patch` opens committed code
(`PatchGuard`; flush and re-protect on drop). Never writable and executable at once:

| Host | Mapping | Write window |
|---|---|---|
| macOS arm64 | `PROT_NONE` reservation; top 64 KiB `MAP_JIT` RWX, doubled on demand | `pthread_jit_write_protect_np(0/1)`, `sys_icache_invalidate` |
| macOS x86-64 (Rosetta 2 probed: MAP_JIT and mprotect both work) | RX | `mprotect` RW/RX |
| Linux x86-64 / arm64 | one `memfd` mapped twice: code view RX, write view RW at another address | none (writes go through the write view); arm64 `dc cvau`/`ic ivau` by `CTR_EL0` line |
| Linux under `--jit-perf`, or when a `memfd` cannot be mapped executable (`vm.memfd_noexec=2`, sandboxes) | RX | `mprotect` RW/RX |

On Linux a write window costs no system call (an `mprotect` pair per install or link
was 3.8k calls, about 40 ms of kernel time, per `micro.py` run of the turbo worker). The
assemblers write `Reservation::buffer` (the write view) and take code addresses only from
`lo`/`hi`; readers of committed code (listings, links, the crash handler) read the code view.
After `fork` both processes still share the file, so each copies its area's committed code
into a fresh `memfd` mapped over the code view (same addresses and bytes) before its next
write window (`pal::memory::slab::realias`, triggered by a `pthread_atfork` generation).
`--jit-perf` keeps one anonymous mapping because `perf report` applies `/tmp/perf-<pid>.map`
and VTune its JIT API regions only to anonymous memory (VTune attributes samples in a
`memfd` view to the file).

On macOS arm64 only part of the area is mapped: XNU copies `MAP_JIT` memory eagerly at
`fork`, at a cost proportional to the mapped size, so a fully mapped 32 MiB area added about
0.3 ms to every `os.fork()`. `MAP_JIT` refuses `MAP_FIXED`, and unmapping a chunk to map it
again at a hint left a hole other threads' mappings took (a lost first chunk failed the whole
area). Each chunk (the first one and every `grow`) is mapped `MAP_JIT` anywhere and copied
over its part of the reservation by `mach_vm_remap` with `VM_FLAGS_FIXED |
VM_FLAGS_OVERWRITE`, which replaces the reserved pages in one step; the copy keeps the
per-thread write protection (a failed remap stops growth). A trace that does not fit the
usable free space grows the area and is assembled again; `reserve_for(len)` grows first (the
baseline tier knows its length). The fork child explicitly selects execute access on its
surviving thread before running callbacks or returning to inherited machine code. The pages
are inherited, but their `MAP_JIT` write/execute restriction is a per-thread setting.

Failures (map, protect, full) are errors that abort the trace; a full area (that cannot
grow) flushes every trace and retries once.

### 10.4 Entry and exit

`x2_jit_enter(th, base, mcode, kbase) -> u64` (naked, per ISA) saves the callee-saved
registers with a frame-pointer chain, reserves 4096 bytes of spill (512 slots, slot 0 for
the arm64 stubs), pins BASE (x19 / rbx) and TH (x20 / r12) and branches to the trace.
`x2_jit_exit_handler` stores all registers into an `ExitState` (512 bytes, jit-ir.md §7.3)
below the spill area, decodes `(trace_id, exit)` from the stub (§7.4), calls
`exit::x2_jit_exit(th, &state, id, exit)`, and either resumes a poll at the guarded trace
entry in the same native frame or finds the entry frame by sp arithmetic
(spill base + 4096: nested entries need no saved-sp stack) and returns the exit word from
`x2_jit_enter`.

`x2_jit_exit` restores exit `k`'s `ExitSnapshot` (Guard, LinkPoll, Raise) or nothing (Sync): each
`RestoreEntry` boxes the raw word of its register, spill slot or constant (`BoxType`: Value,
Int `payload << 17`, I32 sign-extended low 32 bits boxed as immediate Int without allocating,
Float with NaN canonicalisation, Bool, Ptr(kind)) into its slot relative
to the loop BASE (the pinned BASE register at the exit); each inlined `FrameRecord`
(outermost first) gets the four header words `frame::enter_py` writes; `th.depth` grows by
the frames; the high-water mark covers `top`, which `asm::snap::exit_snapshots` raises to
each inlined frame's top (`FrameRecord::top`: `base_slot + max(framesize, nargs)`, what a
frame push covers: the interpreter then writes any register of the frame, gc.md "G1 and the
high-water mark"); `(th.pc, th.base)` = the snapshot pc in the innermost frame. Restoring runs no Python; it allocates only to materialise sunk objects
(`ExitSnapshot::sunk`, jit-ir.md §5.6: allocate all, rooted; replay the stores; barrier; then
the entries at `Loc::Sunk(i)` get object `i`), and a failed allocation turns the exit into
`EXIT_RAISE` with `MemoryError` pending at the resume point. A side trace's head materialises its parent exit's sunk
objects the same way, first, through `x2_jit_unsink_handler` and `exit::x2_jit_unsink`
(jit-ir.md §5.6), taking the parent exit when that fails, unless the side trace inherits
them (`IrBuf::inherits`, jit-ir.md §5.11, behind `ir::inherit::ENABLED`): then the head makes no
unsink call and writes the inherit slots instead. A head that writes slots above the loop
frame (an inlined frame's, the inherit slots) leaves them to the margin every collection
clears above the high-water mark (`ExitSnapshot::head_extent`, `JitEngine::stack_margin`, gc.md
"G1 and the high-water mark"); only one that writes more than `trace::HEAD_MARGIN_MAX` slots
raises the mark, after its unsink call and before its stores. A fast exit block of a snapshot
with sunk objects calls it too, before its write-barrier tests (the call may collect), and
nothing after the call may take the slow path: the handler would materialise the sunk
objects a second time and drop the first ones unused, which a finalizer shows (an
`async_generator_asend` awaitable dropped before its first step warns `coroutine method
'asend' ... was never awaited`). So `x2_jit_unsink` runs the barrier itself
(`exit::barrier_written`) on every generator the snapshot writes back and on the object of
every delayed store the block makes; the block's tests after the call then find none armed. A wide int entry
(`BoxType::Wide`, jit-ir.md §2.1) restores as an immediate int when it fits, else as a big
int allocated after the sunk objects (rooted with them, one per distinct value). A side
trace's head of such an exit calls the unsink handler too (`ExitSnapshot::unsinks`: sunk
objects or wide ints), which publishes the loop frame first and boxes every wide entry into its
slot (an immediate, or a big int), so the head stores none. A fast exit block range-checks
each wide entry in a register before it writes anything (`(raw << 17) >> 17 == raw`) and boxes
it as an immediate, else takes the slow path, whose handler allocates the big int; a wide
constant beyond the immediates gets no block. A seeded step-C head's unsink call also boxes
the wide generator image slots (an immediate, or a big int written into the image above its
top, which the head raises next with nothing allocating in between); the head writes the other
slots. A `Stop` link stores a wide int of its last snapshot as an immediate after the same range
check and leaves through that snapshot otherwise (`store_link_values`/`store_link_slots`).
The link consumes full-width values, even when the last snapshot covers no guard. Every
range check of a link runs before its first store: the stores reload spilled values into
registers whose value is already in its slot, so an exit taken between two stores would read
another value's word from the register the snapshot names. So do
call and up-recursion links (their stores come before the frames and `th.depth` are committed;
arm64 then commits the depth after the stores) and return links (their stores come after BASE
and the depth moved down, where their room check's exit already leaves). A generator call link
is not installed when its last snapshot holds one (`gen_push` committed the generator's frame
earlier in the trace). An exit inside inlined generator
bodies (`ExitSnapshot::generators`, `trace::GenRecord`s outermost first, jit-ir.md §5.8) also
writes each record's image slots into its generator object (barrier) and suspends it without a
sent value at its `suspend` pc (`GenCore::suspend_at`): the innermost at the exit pc, each
outer one at its `ITER_NEXT` over the next (the next record's `resume`). It publishes the
first record's `resume`, the loop frame's `ITER_NEXT`, which re-executes it and so resumes the chain down to the exit pc; such exits are never fast exits and never start side traces. Raising
an image top exposes slots nobody wrote since the allocation (a fresh image is uninitialised above
the binder's prefix) or since a deeper suspension: the collector traces a running object's whole
`[0, image_top)`, so every record lists each slot below its top that was dead when the body was
entered (the recorder seeds them in its slot map: `UNBOUND` locals of a created object, `None`
otherwise), and every writer (exit restore, fast blocks, seeded heads, an in-trace `YIELD`) writes
the whole gap; debug builds assert it in `exit::restore_generator` (numpy `test_warnings`, corpus
`t7/programs/jit_ast_walk_generators.py`). Then exit counters (an exit is
hot at its 10th use, 1st under `--jit-stress`), pending poll bits are serviced (a raise turns
the exit into `EXIT_RAISE`), and Raise exits return `EXIT_RAISE`.

**Published frame before any allocation (exits and heads).** Machine code publishes
`th.base`/`th.pc` only before its own helper calls, so when an exit or a side trace's head
(`x2_jit_unsink`) starts, they may still name a frame that returned before the trace was
entered. Before the first allocation (a sunk object, a big int for a wide value),
`exit::publish_loop_frame` publishes the loop frame: `th.base` = the exiting trace's loop
BASE, `th.pc` = its loop-frame pc (the snapshot pc; inside inlined frames the outermost
call's `ret_pc - 1`, as `Asm::publish_pc`; inside inlined generator bodies the first
record's `resume`). Inlined frames stay unpublished (their values are in the saved registers
and spill area, covered by the conservative scan). Debug builds assert that `th.base` runs
the published code. (x2-w10: deltablue crashed in `report_stack` about once in 40 runs when
a materialised iterator's allocation collected.)

### 10.5 The engine (`jit::Engine`)

**No traces of start-up code.** `vm::program::run` turns recording off
(`JitEngine::set_recording_allowed(false)`) before its start-up steps (faulthandler, `sys`
paths, `import site` with `os` and the encodings) and on again right before the target runs,
for every target (`-c`, script, `-m`, stdin and the REPL); embedders that call code directly
never turn it off. Trips meanwhile start no recording or speculative baseline floor for
traceable code (`Engine::trip`, `Engine::install_floor`). Under `--jit-stress`
recording stays on: its coverage of start-up code is the point. (`-c pass` recorded the
comprehension of `os._get_exports_list` and a side trace: about 0.6 ms of a 10 ms start.)

**Trips wait while a module is imported.** A loop or entry trip that would start a recording
while some frame on the Python stack runs a module or class body (code without `OPTIMIZED`)
of a module the import system is initialising (its globals' `__spec__` has a true
`_initializing`, as CPython's `_is_initializing` reads it) parks the anchor for `IMPORT_TRIP_EDGES` (1000)
more back edges or entries instead (`Engine::waits_for_import`, the event `wait at pc N: a
module is being imported`); the anchor's `IMPORT_TRIP_WAITS`th (4th) such trip records as
usual. A body that runs otherwise never waits, whatever its `__name__`: the script, `runpy`
and `-m`, `exec` of source in any namespace, `importlib.reload`, an embedder's module function
(a harness that runs a program under another name is no import). Initialisation loops (enum and dataclass construction,
`re` compilation, tables) mostly end within a few hundred passes: `import asyncio` started 58
recordings and installed 36 traces, 54 M of its 624 M instructions (w43-linux), none of them
now; a loop that runs past 4056 passes during an import is traced.

**A loop's first trip waits.** Under the baseline tier, at the default `--jit-hotloop` and
without `--jit-stress`, the first trip of a root loop's anchor in its code's first activation
(one `ENTER` since the code's counters were armed) parks it for `FIRST_TRIP_EDGES` (1000) more
back edges instead of recording: every JavaScript loop's, and a Python loop's when it is known
to end within those passes (a relational latch on two immediate integers, a sized `for`
iterator) and no loop of its code encloses it (`Engine::ends_within_wait`)
(`Engine::waits_first_trip`, the event `wait at pc N: first trip`); its next trip records as
usual. The trip itself still installs the baseline floor and enters a numeric region, unless
the loop body calls out and the floor would not pay for itself over the wait
(`Engine::floor_waits`: `TEMPLATE_GAIN` per instruction and `CALL_GAIN` per call of one pass,
times `FIRST_TRIP_EDGES`, against `FLOOR_COST_BASE` plus `FLOOR_COST_PER_WORD` per word of
the code); a loop that runs on trips again after the wait and compiles then. A
recording and its machine code cost as much as thousands of baseline iterations: a driver
loop of 192 passes in code compiled afresh for each run of a benchmark recorded two traces,
about 4 M instructions a run, none now; `textwrap.wrap`'s first call recorded two roots for
loops of 145 passes (about 120 µs, the call itself 28 µs). A Python loop that runs on, or
comes back with an enclosing loop, does not wait: a thousand of its passes in the interpreter
cost more than recording early (four frames raising an exception per pass doubled
`raise_frames`; held-back inner rows gave a typed-array kernel a worse trace tree, +25%). Nests and
side traces do not wait.

**A loop about to end does not record.** A root loop trip whose loop has at most one more
iteration in its frame (`Engine::ends_soon`: a relational latch on two immediate integers one
step from failing, or a `for` iterator with one item left: a range, list or tuple iterator,
or a JavaScript array value iterator over a dense array) takes the abort that recording would
end in (`left the loop`: its penalty, a nest given up, the count of recordings that left) without
recording it (the event `wait at pc N: loop ends`), and leaves the code without its baseline
floor for now (`Engine::floor_waits`): an enclosing loop or a later call compiles it at its
own trip. Trips that keep landing at a loop's end
(a baseline frame reaches its trips there) come back at the penalties' varying counts, as
before. A short inner loop's trip hands its nest to the enclosing loop at its
next back edge; in fresh code that edge often starts the enclosing loop's last pass, and the
abandoned nest recording cost about 3 M instructions a run in a benchmark that re-runs its
module.

- Trips of an anchor that has no trace, is not blacklisted, while not inhibited, go to the
  registered `TraceCompiler` (`Engine::set_compiler`: `start`, `record_sink`, `abort`,
  `report_roots`, `as_any`; `jit::install` registers the recorder `record::TraceRecorder`). An
  `Abort` re-arms the anchor's hot counter from a 64-slot penalty cache: 72 at the first
  abort, then doubled plus 4 random bits, blacklisted above 60000 (LuaJIT `penalty_pc`).
  Blacklisting is an address set plus a counter of 65535; no bytecode changes.
- That per-anchor and per-code state (penalties, blacklist, retirements, waits, nests, the
  failure budgets, the baseline tier's refusals) is keyed by addresses, so it goes when its
  code object dies: every way into it notes the code (`Engine::note_code`), and each
  collection's `sweep_weak` forgets the state of noted codes it finds dead, before their
  memory can hold a new code object (at once, or at the next `note_code` while the state is
  in use). A new code object at a dead one's address starts afresh: 300 fresh copies of a
  module take the same path, where 170 of them once inherited a dead copy's penalties.
  Anchors root their code and never go this way.
- `install_trace(spec, assemble)` (`TraceSpec`: code, anchor, kind) patches the anchor first
  (refusals leave nothing), runs the assembler in the reservation with the new trace id (it
  returns `Placed`: buffer offsets of the first byte and the entry, the offset of exit stub
  0 from the first byte, the runtime snapshots and the embedded roots; it must not allocate
  on the GC heap, run Python or re-enter the engine), commits, and records the trace
  (`Rc<Trace>`) and its anchor with the saved byte. Slow dispatch caches the saved byte and
  target together, including baseline and armed stitch targets. Quickening, changing the
  target, or removing the anchor invalidates its cached entry. Trace ids start at 1 and
  are contiguous within a generation; slow exits index its trace vector by id minus the
  generation's first id. A flush advances the first id; an older id cannot alias a new trace.
  Each side trace retains its original root directly: exits use that tree for progress and
  accounting even if the same bytecode word has since acquired a different root.
- **Side traces** (LuaJIT `trace_hotside`): when an exit of a guard snapshot (at any frame
  depth; no generator record) has fired `hotexit` times and resumes the interpreter at an instruction that is no anchor, the
  engine starts a side recording there (`TraceStart::parent = ParentExit { trace, exit }`,
  slots handed over in memory). A hot guard exit (not one a fast exit block ran down to
  zero) that resumes in the loop frame at the anchor of another tree's loop trace (an outer
  loop leaving into its inner loop's trace) starts none: outside JIT stress it counts, restores, claims that
  anchor's fast-entry slot with the slot's own checks (§10.7) and enters the trace from the
  exit handler, skipping the exit policy and the interpreter; a failed claim resumes the
  interpreter at the anchor. With a baseline floor and outside JIT stress, JavaScript
  non-tail guards use a minimum `hotexit` of 256: the fast restore block still promotes
  on the third hit, but cold variants need not pay to optimize and install a side tree.
  A root entry's initial guard retains the normal threshold so it can train before
  the entry-mismatch check retires it. Return and loop tails retain their usual link
  threshold. The recorder ends it at the first anchor it reaches (or back at
  its start) with a final snapshot there. It also ends at the header of a loop the baseline
  tier runs as a native numeric region, and at the header of a loop outside its root's loop
  (any loop, under an entry or stitch root), as an entry trace does: unrolling such a loop
  would record until the trace grew too long. It stops there only after `OUTER_LOOP_UNROLL`
  (2) passes of an untraced loop, though: arrivals through exits never pass that loop's anchor,
  which counts only the back edges the interpreter runs, so a loop of one or two passes per
  arrival (blockTokens' `while` over the next blank lines, after the block extensions' loop
  trace) never tripped and every arrival ran interpreted. A loop that encloses the root's loop is the
  exception (`Recorder::encloses_root`): one pass of it leads back to the root's anchor, so an
  inner loop's exit side trace runs the outer body and links back into the inner loop's trace,
  one transition per outer iteration. A root recording at such an outer loop that would only
  link into the inner loop's trace, when every path through the outer loop passes the inner
  loop's code (`engine::loop_passes`), aborts (`outer loop runs into its inner loop's trace`)
  and gives its header up at once. When that anchor has a trace, the side trace links
  to it (`Input::link`: the tail polls before writing the snapshot back into the frame and
  jumping to the trace's entry). A root guard and a side trace can otherwise cycle without
  reaching the root loop's poll. A pending poll restores the tail snapshot and services the
  breaker at the link destination. Without a link the tail exit resumes the interpreter
  there (root traces still abort on inner loops, as in
  LuaJIT: the inner loop's side trace runs the outer body). `install_side_trace` assembles it
  with `Input::parent` (the head stores the parent exit's values into the frame) and patches the
  parent's exit to jump into it (`asm::{x64,arm64}::patch_exit` through `McodeArea::patch`). A
  side start that aborts resets the exit's counter; after `SIDE_MAX_ABORTS` (4, LuaJIT
  `tryside`) the exit never starts one again (a `generator fragment` abort counts twice: what
  the path from that exit runs to does not change, so one seeded and one restored recording
  find out). No decline or retirement applies to side traces.
  A side trace about to start from an exit inside inlined generator bodies of a tree rooted
  in generator code is refused, and the root retired for good (`a generator chain deeper than
  its trace`), once `START_CHAIN_MAX` (4) such side traces of the tree start at the same pc
  (`Engine::unrolls_generator_chain`): a loop over a chain of generators deeper than its
  trace inlined (a sieve of filters, each over the previous one) fails the innermost body's
  guards at every level below and would grow one side trace per level, entered from the
  interpreter at each level for each item (26 traces, 300 KB, 12 to 17% slower than the
  interpreter for a chain of 1000). No resume link keeps such a chain in machine code yet
  (ADR 0092 links `yield from` only).
  Limits (LuaJIT): the *tail* exit of a trace without `LOOP` (its last snapshot, `Trace::tail`,
  set by `jit::compile`) is its normal end and never hot; an exit of a side trace that resumes
  at the side trace's own start made no progress. After `UNLINK_START_EXITS` (1024) such exits,
  the side trace is unlinked from its parent exit (the original stub bytes, saved by
  `link_exit`, come back) and that parent exit is given up, unless the root is retired
  instead (below). A root trace stops growing side traces after `MAX_SIDE` installs
  (100, `maxside`) or once the installed side code reaches its byte budget: 128 KiB, or 32
  times the root's own code (`SIDE_BYTES_PER_ROOT_BYTE`) up to 1 MiB. A side trace inlines
  about as deep as its root, so a root of deep inlining has side traces about its own size
  (the marked lexer's 17 KB `blockTokens` loop: 6 to 30 KB each; a flat 128 KiB gave up
  exits taken four times per document for good). The byte budget
  also limits compilation in trees with a few large side traces. Within one tree at most
  two sides install at a resume instruction (including starts inside inlined functions,
  distinguished by code address and inlined-frame depth, so recursion unrolled to several
  depths gets a budget per depth). A start inside inlined frames gets that budget for each
  copy of its site in the root: a strip-unrolled body (and its copy after `LOOP`, counted
  once) repeats an inlined callee once per recorded iteration, each with exits of its own
  (a filter callback whose verdict varies per item). Inside a frame of
  `JitPolicy::BOUNDED_LOOPS` code (window bodies, whose loop every recording unrolls) it gets
  at least `LOOP_UNROLL` times the budget. The loop frame's own sites keep two: more sides
  at a polymorphic header grew longer chains (richards 20% slower). A `RETURN` gets
  `MAX_RETURN_SITE_SIDES` (8): each side there is a return link into one more caller's
  continuation (a reactive `computed`'s `() => node.read()`, read from many places, sent
  every return into a third caller through a slow exit: 36 k per engine.tsx run). Return links of an outermost frame returning into its own
  code are exempt: recursion needs one per self-call (PLB binarytrees' `createTree` returns
  into both its calls and `main`; capped, it ran 2.7× slower). So are exits of a branch's
  outcome guard (`SNAP_BRANCH`, `ExitSnapshot::branch`): each side is another path through the
  body, not one more variant of an access at the site, and the tree budgets bound them; capped,
  the third path of a numeric branch resumed the interpreter for good. Unlinking a side does
  not refund the budget. A
  side starting at a JS dictionary's `JS_GET_PROP`, `JS_GET_ELEM`, or `JS_LOAD_METHOD`
  already took an exit there, so even the first side reads a string-keyed own data
  property without specializing its layout: a plain-dict probe, or a descriptor-aware
  probe. A side recorded on a named or computed miss can return `undefined`
  without an interpreter step when the receiver is an exact, descriptor-free
  non-global dict and its default root prototype also lacks the key. Both
  absences are guarded; a probe needing Python comparison is not a miss.
  Other lookups use the interpreter step or exit before the instruction.
  A root-frame side starting at a `JS_GET_PROP_CACHED` whose live PIC hits, and any
  `JS_GET_PROP_CACHED` no specialized lowering accepts, call the site's PIC data/absence
  action (`js_property_ic`) without caching its result; an untrained site, getter or proxy
  exits. A `JS_GET_ELEM` with a non-`@@iterator` symbol key (identity-guarded) on an exact dict
  whose symbol entries read as raw data probes the live receiver's own table
  (`js_dict_symbol`), so differently shaped receivers share the trace; an own miss reads
  `undefined` when the recording also pinned the key's absence from `Object.prototype`
  by its keys version, and otherwise (or on a declined receiver) the helper exits.
  A `JS_SET_ELEM` adding a symbol pair to a plain JS class instance guards the symbol's
  identity, the class version, the exact header word (inline count and capacity) and each
  existing pair's key, then stores key, value and the new count without a gap.
  A method hit still guards the callee and its receiver convention. At a saturated
  `RETURN`, the interpreter returns normally instead of arming more callers. Exits inside
  inlined generator bodies keep their separate consumer-start policy above. Entry traces: once
  `SHORT_RUN_MIN_ENTRIES` (64) entries ran, more than half of them leaving through the entry
  guards (snapshot 0, never a fast exit, so the engine counts it) retires the trace and
  blacklists its anchor.
- **Capacity.** Only the machine-code area (`--jit-maxmcode`, §10.3) bounds the traces: there
  is no trace-count limit (LuaJIT's `maxtrace`) and compiling never stops for the run. A root
  install that finds the area full flushes everything (`[jit] flush (machine-code area full)`,
  as LuaJIT's `lj_trace_flushall`) and assembles again; a side install that finds it full
  aborts (its parent may be on the native stack) and the next anchor trip with no trace
  running flushes. The flush clears penalties, blacklists and failure budgets, so a hot loop
  records again after `--jit-hotloop` iterations. Trace metadata (snapshots, exit counters,
  roots) grows with the code, so the area bounds it too. Individual cold traces are not
  evicted: the area is a bump allocator whose code is reclaimed whole, and traces link into
  each other (parent exits, stitches, entry links), so a partial eviction would need a free
  list and the unlinking a flush does wholesale. A long-lived program (the omp TUI: 3000
  traces, 7.5 MB, by the time its model picker opens) used to hit the former limits (1000
  live traces, then two flushes, then no compiling for the rest of the run) during startup
  and ran everything after it in the interpreter.
- **Nested activations.** A trip is refused while a trace entered in the current driver
  activation still runs: the interpreter only steps that trace's `CALLG`s there, and a
  recording would return into machine code. A trip in a driver activation that a running
  trace's helper started (a native's callback, a non-inlined call: `frame::run_nested`)
  records: that activation runs to its end before the trace resumes, and a recording ends or
  aborts at its root frame's return or raise. `run_nested` saves the engine's running trace
  activations (`JitEngine::running_traces`) as `JitLocal::floor_running`; the trip compares
  the current count with it. Before, any running trace refused every trip: in the omp TUI a
  render-loop trace stayed on the stack under all UI code, which then never compiled.
- **Recording churn.** `mostly fallback` and `exception` (an entry of a function that raises
  with no handler in its frame) give an anchor up at their second occurrence in a row
  (`QUICK_GIVE_UP`), and `empty trace`, `no live sets` (a code too large for its live sets,
  codegen.md §1.3.2) and, for an entry, `raise out of the frame` at once.
  Every code object has a failure budget: after
  `CODE_FAILURE_BUDGET` (12) given-up recordings (`PRODUCTIVE_FAILURE_BUDGET`, 48, once it has
  an installed trace) it starts no more recordings (root or side) until the next flush.
  Recordings are bounded by counts only (this budget, penalties and blacklisting, the
  machine-code area): no rule reads a clock, so the same program makes the same decisions on
  any machine load. (The former record-time budget, 50 ms and 5% of the engine's lifetime,
  cut raytrace's side traces 27–35 on a loaded machine: 14% slower.)
- **No identical re-recordings.** An anchor retired as unprofitable is re-recorded only after a
  new link target (an entry or stitch trace) has been installed since; until then its trips
  are parked (`State::unprofitable`, cleared on flush). Its second unprofitable trace
  blacklists it.
- **Loops left early.** A loop anchor whose recordings were given up with "left the loop" twice
  records again only after its counter, armed with `LONG_LOOP_EDGES` (16), trips again in the
  same frame (base) that armed it: an activation that iterates long, not a few iterations per
  call. Such a loop counts as short (`Engine::unroll_inner`): while it has no trace, root loop
  and side recordings of its frame unroll it (up to `LOOP_UNROLL` back edges) instead of
  aborting (`inner loop`) or stopping at its header.
- **Linked traces' windows.** Entry and stitch traces are judged after `LINKED_RUN_MIN_ENTRIES`
  (256) measured entries rather than 64: their call, return and continuation links form over
  time. In every window, past the first `TIMED_RUN_HEAD` (16) measured entries, measuring is
  sampled: `SAMPLE_GAP` (15) fast unmeasured entries follow each measured one, so a window spans 16 times its measured entries. A trace whose tail links back to its own start (up- or down-recursion,
  `Trace::self_link`) is judged by the loop rule. A `Return` tail re-arms its fast counter with
  `RETURN_REARM` (1024): each slow tail exit arms the continuation of the caller it returns
  to. Once that continuation has a trace, the hot tail grows a side trace at the `RETURN` (a
  bare return link into it; its caller guard's exit grows the links to the other callers), so
  recursion whose recorded path is the base case returns in machine code. A stitch root that
  is such a bare return link (anchored at the `RETURN`) whose caller guard's hot exit finds the
  site's return budget used up is retired for good (`returns into more callers than it
  links`): its links keep running the callers it links, and the returns into the others leave
  at the `RETURN` through fast exit blocks (the anchor is released, below). A class call's
  `__init__` returning through its `CONT_INIT` frame counts as a plain return. An entry trace
  entered (slow, sampled) `CALLER_ARM_ENTRIES` (64) times from one interpreted call site
  (`JS_STITCH_WARMUP`, 256, for JavaScript callers outside JIT stress) arms
  the code after that call as a stitch point (`Engine::note_interpreted_call`), so the callee's
  returns can link into a trace there instead of the interpreter. A root trace of the caller
  whose stitch tail ends at that call (recorded before the callee had an entry trace) is
  retired then, so its re-recording links into the callee (`Link::Call`).
  A stitch retired because its exits keep returning to its own anchor waits for at least
  `STITCH_RETRY_ARRIVALS` (512) actual arrivals at the rearmed continuation before recording
  again, even if a callee is already hot. A larger `hotexit` still wins. Installing a new
  stitch there or flushing the trace generation clears this backoff.
- **Loop nests (ADR 0161).** A loop trip of a short `for` loop (fewer than `LOOP_UNROLL`
  items left, `record::iter::remaining`, and fewer than that in all when
  `record::iter::consumed` knows how many were handed out) does not record it the first
  time: it sets the hot counter of the innermost loop around it to 1
  (`Engine::defer_to_enclosing`: the loop of the same code containing it, else the loop of
  the caller containing the call, `return_continuation`; in `OPTIMIZED` code, not blacklisted,
  anchored or in `no_nest`), notes the header in `deferred` (handed over once), the outer
  header in `nests` and the pair in `handed` (codes rooted). `--jit-dump=trace` prints `defer
  loop at pc A to the loop at pc B`. A trip of a header in `nests` starts a recording with
  `TraceStart::nest`, put off to the next back edge (at most `NEST_WAITS` = 4 times) while
  the loop's own iterator has no item left. Such a recording aborts instead of stitching or
  falling back (`Recorder::fall_back`), instead of linking into another loop's trace, and
  when its loop optimisation fails (`loop nest does not close`); its abort is an ordinary one
  for the header (penalty and all), announced as `loop nest at pc A given up`. A hot guard
  exit of an installed nest root inside a loop that handed its trip on (`Engine::nest_left`:
  the exit's pc, or the return pc of one of its frames, lies in such a loop's extent, the
  root's own loop apart) retires the root (`loop nest at pc A left at exit E`, then `loop
  nest left its path`). An installed root loop trace that unrolled inner loops registers them in `nests`, `deferred`
  and `handed` the same way, even when the outer loop tripped first (for example while an inner
  JavaScript loop ran inside a baseline numeric region). Either failure calls
  `Engine::nest_failed`: the header moves from `nests` to `no_nest`, and every inner loop gets
  any active baseline numeric region retired, its counter set to 1 and enters `nests` when loops
  handed trips to it in turn, else `prompt` (an ordinary recording, put off like a nest's while
  its iterator has no item left). Likewise, an outer root loop recording that aborts with
  `inner loop` at a straight-line (non-branchy) baseline numeric region retires that region and
  arms its counter to 1 so the inner loop can trace and link the outer loop back via a side
  trace. A flush clears all of it. An engine without a backend (nothing installs) never hands a
  trip over.
- **Short inner loops.** `Engine::unroll_inner(header)` (blacklisted, retired for short runs, or
  last given up as "left the loop") and `Engine::short_inner_trace(header)` (a live loop trace
  whose measured runs, at least 64, average at most `SHORT_INNER_NANOS` = 60 ns modelled plus two passes over its work) let a root
  recording unroll an inner loop instead of aborting at it (LuaJIT `innerloopleft`).
- **Triage knobs** (`engine::Knobs`, read once from the environment when the engine starts; any
  value but empty or `0`): `X2_JIT_NOSIDE` (no side traces), `X2_JIT_NOENTRY` (no entry
  traces), `X2_JIT_NOFAST` (no fast exit blocks), `X2_JIT_NOELIDE` (no elided raises), `X2_JIT_NOINLINE` (the recorder inlines no
  calls), `X2_JIT_NOSINK` (no allocation sinking); the recorder reads the last two from
  `Options::knobs`. `X2_JIT_NOSUNKSIDE` starts no side trace from an exit with sunk objects.
  `X2_JIT_NONEST` hands no short loop's first trip to the loop around it. `X2_JIT_NOPAIR`
  packs no square roots or divisions in pairs (jit-ir.md §5.12).
  `X2_JIT_VEC` (default on; set `X2_JIT_VEC=0` or `-vec` to disable) controls AArch64 NEON and
  x86-64 SSE2 vectorization for counted private `Float64Array` (`f64x2x2`) and
  `Int32Array`/`Uint32Array` (`w32x4`) typed-array maps and bounded four-lane word packets
  (`slp4`). On x86-64, packets requiring word multiplication stay scalar without SSE4.1
  (jit-ir.md §5.13).
  `X2_JIT_NOFUSEDKERNEL` runs fused big-int regions (jit-ir.md §2.1) on the portable
  executor instead of their generated AArch64 limb loops (`jit::bigfuse`, one per distinct
  region shape, shared by all traces, at most 256, kept for the process's life);
  `X2_JIT_FUSEDSCALAR` keeps those loops on general registers (no NEON).
  `X2_JIT_NOTYPED` makes no typed native calls in either tier (jit-ir.md §6.3; natives with
  a sig take their other paths; read by `helpers::typed::disabled`).
  `X2_JIT_NOSTITCH` arms no stitch points; `X2_JIT_NODIRECT` makes fast entries call the
  trampoline instead of the direct entry; `X2_JIT_SHORT_NANOS=N` sets the
  short-run limit; `X2_JIT_TRIP_WINDOW=N` sets the JavaScript trip window in bytes (§10.1; `0`
  turns it off); `X2_JIT_TRACEMAX=N` / `X2_JIT_SIDEMAX=N` refuse installs after the first `N`
  traces / side traces (bisection); `X2_JIT_SKIPTRACE=N` refuses only the `N`th install (counted the same way);
  `X2_JIT_FASTMAX=N` gives no fast exit blocks to traces whose
  id is above `N`. A snapshot with no referenced exit stub (e.g. its guard was folded away)
  needs no fast block. `X2_JIT_CALLGMAX=P` sets the recorder's quality gate (a trace with more than
  `P` percent (default 50) of its recorded instructions run as `CALLG` steps, each step weighted
  as 4 instructions, is not installed: `mostly fallback`; a side or stitch trace only when it
  is nothing but `CALLG` steps). `X2_JIT_VERIFY` verifies each closed recording's IR in
  release builds too (§11).
- **Retired roots.** Retirement unpatches the anchor, but other traces' tails still jump to
  the retired root's entry (a `Stop` link from a stitch, entry or side trace, a call, return or
  generator-call link, a fast tail linked to a loop, the root's own recursion link), with the
  state in memory at the anchor as every link leaves it. The engine keeps the retired roots
  of each anchor until the next flush (`Engine::superseded`) and:
  - **moves the links** when a new root is installed at the anchor (`Engine::adopt_links`,
    called by `jit::compile` once the new root's floor is set): the retired root's entry is
    overwritten with a jump to the new root's entry, which has the same contract. Only when
    every jump into the old entry guarantees the room and frames the new root relies on
    (`Trace::entry_link` ≥ the new root's floor, §14 "Room"; a recursive root's own link
    guarantees only what its recording reached), the kinds match and no loop back edge lands
    in the patch (`ENTRY_PATCH_BYTES`: 5 bytes on x86-64, one instruction on arm64;
    `Trace::entry_link` is `None` then). The new root counts as linked into (`link_in`).
    A root retired because its call got a trace to link to (below) stopped at that call
    with an exit to the interpreter: its callers now continue in the re-recording.
  - **cuts the links** of a root retired for dead-end exits (`DEAD_END_EXITS`, below;
    `Engine::cut_entry`): its entry jumps to its exit 0 (`patch_entry_exit`, as for an
    invalidated root; only when exit 0 restores nothing but constants), and that exit
    restores and continues in the interpreter at the anchor without counting, growing a
    side trace or declining (`Engine::exit`, the path of a retired generation's exits).
    Otherwise every pass of a trace linked into it ran its code to an exit that costs more
    than interpreting. A later root of the anchor adopts the cut entry as above.
  - **releases its anchor** (`Engine::release_anchor_exits`, also for an invalidated root):
    the exits of its tree back at that anchor (an entry root's entry guards included) no
    longer need the slow path, since the next entry attempt there runs the anchored
    instruction or enters the anchor's next root, never this tree. Each such exit a fast exit
    block can restore (`compile::fast_eligible`) gets one at its next exit (promotion is
    tried once an exit has fired three times), armed with `u32::MAX`; such an exit grows,
    declines and retires nothing (`Engine::exit`). A cut entry's exit 0 gets its block at the
    next link. Before, links into a retired root left through slow exits for good (72 k per
    lexer run at a retired `TextStops.textLength` loop, 81 k at an invalidated stitch).
  - **unlinks same-frame tails** when the anchor is blacklisted (`Engine::unlink_blacklisted_tails`):
    with no successor to adopt them, a tail that jumped to one of the retired roots exits at
    the anchor instead. The exit counts in the linking trace and can grow a side trace there
    after a warm-up count, letting traces on the paths beyond the anchor install first.
    A hot stitch then records again so its earlier sides do not constrain the new tree.
  Any other retired root keeps running for the links into it until a new root adopts them:
  entered by a jump it has no entering cost, which is what most retirements charge it with.
  `Stats::links_moved` and `links_cut` count both; `--jit-dump=trace` prints `move the links
  into trace A to trace B` and `cut the links into trace A`.
- **Exits back to the anchor and retirement** (root traces): an exit of any trace of a tree
  (a tail exit included) that resumes at the root's anchor makes the next entry attempt there
  run the anchored instruction (`decline_once`, LuaJIT exits to `startins`). While the root
  holds its anchor, such exits get no fast exit block,
  so every one reaches the engine: progress is structural, never left to a clock rule (19:12
  debug richards spun between the root's class guard at the scheduler header and its side
  trace's guard at the same start, through the side's fast block). A side trace's guard at
  its own start that fails grows a side trace there in turn (another receiver class at a
  polymorphic header), up to `START_CHAIN_MAX` (4) traces deep. Not at a guard flagged
  `SNAP_DECLINED` (`Recorder::guard_accepted`: a helper returned `MISSING` for inputs it
  declines, jit-ir.md §5): the next link would record the same call and decline the same way.
  When no chain can grow, slow and fast exits both count toward `UNLINK_START_EXITS`.
  Once hot, the fast exit block is armed with the exits left, not `u32::MAX`. If those exits
  account for at least 3/4 of a loop root's entries (slow and fast) and do not resume at
  an anchor holding or awaiting a trace, the engine retires and penalises the root and cuts
  its incoming links when possible. Unlinking only the last side trace would leave the
  failing chain in place. Otherwise the side trace is unlinked and its parent exit goes to
  the interpreter, so a declining helper does not run twice on every pass. When such an exit
  of a loop trace is hot and a slot the root loads as an `int` now holds a big int (an
  accumulator crossed 2**46), the root is retired at once: its
  re-recording reads the slot as a wide int (`Trace::int_slots`). A hot exit of a root loop
  through a snapshot flagged `SNAP_DICT_GET_MISS` or `SNAP_SPECULATED` (a `dict.get` recorded
  missing now hits; a speculated divisor or absent-key filter bit varies, below) retires the root once per anchor and kind for
  *retraining* (`Engine::retrain`): the give-up is counted like any other, but the anchor's
  counter is parked at 1, so its next arrival records again. A wait of the penalty would let
  the interpreter run the loop, calls included, until the entry anchors of the functions the
  trace inlined trip (with the baseline tier their threshold is the lower one), and the
  loop, recorded last, would end at a call link into an entry trace instead of inlining the
  call (lru: 1920 instead of 1530 instructions per iteration). So does the hot exit of the
  type check of a *carried slot* that now holds a value of another type
  (`retire trace N: a loop-carried slot changed type`), wherever that exit resumes (at the
  anchor when the check is the trace's first guard, else inside the iteration). A carried
  slot (`Trace::carried_slots`, computed by `jit::compile` from the installed IR) is a frame
  slot whose value in the loop snapshot is the left operand of a `PHI` whose right operand
  is computed from it, directly or through other `PHI`s (`s += v`; `a, b = b, a + b`): an
  accumulator, whose type at the header follows from its own history, so the check fails at
  every later pass (a JS sum that passed 2**46 is a float for good). The slot's type is
  compared by the recorder's own mapping (`record::value_type`) with the type its first
  `SLOAD` in the trace checks; the check's exit is the snapshot of that `SLOAD` (up to
  it the trace has not written the slot, so the frame holds the header's value). A slot
  the body fills from elsewhere at every pass (a loop's item, whose type may differ from
  one pass to the next) is no carried slot; an `int` slot holding a big int stays with the
  wide-int rule above. A loop's item or invariant retrains the same way (`retire trace N:
  a loop's item changed type`) when the hot exit is a type check of the pre-roll
  (`Trace::item_slots`: a type-checked `SLOAD`, or a guarded `UNBOX` of any value, whose
  checked value a frame slot holds at the exit, the snapshot's or the load's own, other than
  a carried slot's) and that
  slot now holds another type: one run of the loop over ints, the next runs over floats
  (spectral-norm's `sum(u_j / f(i, j) for j, u_j in enumerate(u))`: 4.4 ns per item
  through the side trace, 1.45 ns retrained; `for x in a: s += x / 3` 5.8 ns against
  0.84 ns; a JS `s += a[i] / 3` 6.8 ns against 1.25 ns). Items whose type varies from pass
  to pass fail their check inside the loop body, rarely the pre-roll's, and keep side
  traces after at most this one retraining. Without the rule the exit grew a side trace that
  ran each iteration from its own slot loads and guards back to the root's failing check
  (generator.js: 13.5 ms, 4.2 ms retrained; `s += i * 1048576` over 2e7 items: 87 ms, 14 ms
  retrained). Each kind of retraining (a table or speculation, a carried slot, an item)
  happens once per anchor (`Engine::take_retrain`), and only while the anchor has retired
  fewer than `MAX_RETIRES - 1` traces: a type that changes again, or alternates, gets the
  side trace, so no loop is recorded more than once for each kind and none is blacklisted
  by a retraining. One kind does not use up another's: `s = 0` before `for x in a: s += x / 3`
  retrains the loop on the carried `s` (an int at each call's first pass) during warm-up
  over ints, and items that are floats later still retrain it (4.6 ns per item through the
  side traces, 0.8 ns retrained). When such an exit of a loop trace is hot and
  recordable, it first grows a side trace that starts at the anchor itself (the recorder runs
  the anchor's saved instruction and links back to the root at the header). So does a stitch
  root whose first guard rejects its arrivals (a branch on the call's result taken the other
  way: 35 k exits per lexer run at blockTokens' `isBlankNewline` loop); an entry root's entry
  guards are judged by `note_entry_guard_exit` instead. A side trace's hot exit back at its
  loop or stitch root's anchor after the side trace's progress (a side trace that recorded the
  loop's last pass, whose guard on the loop condition fails at every other pass: blockTokens'
  `lineStarts.push` loop, 23 k exits per lexer run) starts its side trace there the same way,
  instead of every such pass running an iteration in the interpreter. Otherwise, once
  it has fired `hotexit` times and accounts for at least 3/4 of the trace's entries, the
  trace is retired (anchor unpatched and penalised, re-recorded later; the `MAX_RETIRES`
  (3)th retirement blacklists the anchor). An exit inside inlined generator bodies of a root
  loop trace resumes at the consumer's `ITER_NEXT` (the anchor or another instruction of the
  loop frame): its side trace starts there after the full restore (no head; the recording
  re-inlines the suspended generators). It is not linked into the exit stub (a head cannot
  rebuild generator frames). Instead the exit's fast exit block, which does that restore,
  has its return patched into a jump to the side trace (`fast_exit` reports the block's
  return address, `patch_fast_tail` encodes the jump; the exit's counter is re-armed to
  `u32::MAX`), so the restore runs straight on into the side trace. Without a block, an exit
  resuming at the anchor sets `redirect` and the next entry attempt there (declined for the
  root) enters the side trace. When the slow exits inside inlined generator bodies that nothing can grow from
  reach `DEAD_END_EXITS` (4096) in a trace and at least 3/4 of the tree's entries, the root is
  retired (unless the exit resumes at an anchor holding or awaiting a trace). Profitability is modelled from what each
  run did, counted exactly, never from a clock: a measured root entry (`x2_jit_enter` to its
  return, exits and side traces included) notes where it left the root frame, its slow exits
  (the engine's exit count over the run) and, for a `for` loop over a range or a sequence, its
  iterations (the iterator's progress, read before and after). Its work is
  `Trace::work_before(resume pc)` plus the iterations over half the loop trace's work; it costs
  `RUN_ENTRY_PICOS` (5 ns; `ROUND_TRIP_PICOS`, 7 ns, for a run of a trace without `LOOP` that
  ends back in the interpreter in its own frame: fitted on getter-sized entry traces) +
  `SLOW_EXIT_PICOS` (100 ns) per slow exit + `TRACE_IR_PICOS` (230 ps) per IR instruction of
  that work, the interpreter `IR_PICOS` per instruction (windows sum picoseconds); a loop
  whose iterations cannot be counted is a long run (`UNMEASURED_LOOP_NANOS`, 10 µs, counted
  as interpreter time too), except in a generator's own frame that Python resumed (no
  `INFO_FEED_RESUMER`): that run ends at the frame's next `YIELD` at the latest and is
  modelled as the pass that left (`work_before(resume pc)`, no full iteration). Runs are
  judged on window averages of these modelled times.
  A fast exit block of a snapshot with sunk objects calls into Rust to materialise them
  (`exit::x2_jit_unsink`) on its way back to the interpreter, which no slow exit counts:
  each such call of a measured run takes `UNSINK_PICOS` (80 ns: about 870 instructions a
  call on x86-64 against about 1,100 for a slow exit) off what the window saved
  (`Engine::note_unsink`), when the run's work is counted. Only calls of the measured root's
  own tree that leave to the interpreter count: not a side trace's head (the exit is
  linked), not the tail of a trace that links into other machine code, and not an exit of
  another tree the run linked into, whose savings a linked run's model does not hold either.
  (A loop trace over a chain of async generators left through such a block at every entry
  and looked profitable at 29 ns a run: 41% and 77% more instructions than the interpreter
  on coro-prime-sieve 1000 and 4000; an entry trace that links into a loop whose exit
  unsinks, nbody's `advance`, must not be charged for it.)
  A looping trace is unprofitable when its average run is below `SHORT_RUN_NANOS` (10 ns,
  `X2_JIT_SHORT_NANOS` overrides); a trace in generator code (a fragment re-entered at every
  item) when it is below `RECURSIVE_SHORT_NANOS` (25 ns) or its runs cost more in total than
  the interpreter would (slow exits make a run cost more, not longer: a fragment leaving
  through one at every item averaged above the limit and stayed). Every other trace without `LOOP`
  (entry, stitch, a root whose loop did not close, one whose tail links to its own start or
  into another trace: its modelled run covers its own pass only) is unprofitable when its
  runs cost more in total than the interpreter would for the recorded work before the exits
  they took (`Trace::work_before(resume pc)`: IR instructions before the last snapshot
  resuming there, set by `jit::compile`; a helper call counts `CALL_WORK` (40) instructions
  more, the work it does in the interpreter as in the trace, while a `CALLG` step counts as
  its one instruction: it runs the interpreter's own handler and saves nothing, so a stitch
  fragment of steps between calls models as the short run it is; `IR_PICOS` = 700 ps each,
  `X2_JIT_IR_PICOS` overrides), unless the average run is `LONG_RUN_NANOS` (150 ns) or
  longer. A loop in generator code is never a short inner loop (it leaves at each `YIELD`). At the end of a
  window of `SHORT_RUN_MIN_ENTRIES` (64) measured entries since the trace tree last grew, an
  unprofitable trace is retired (penalised, re-recorded
  later, where call and return links may now reach further; the `MAX_RETIRES`th retirement
  blacklists the anchor); a profitable window lets the trace run unmeasured for
  `UNTIMED_ENTRIES` (4096) entries before the next window. Entry looks the anchor up in a
  256-slot direct-mapped cache (anchor address bits), filled from the anchor map on a miss and
  cleared when anchors change.
- **Allocations** the sink pass leaves (`NEWTUPLE`/`NEWLIST`/`NEWOBJ`, guarded) call
  `alloc_tuple`/`alloc_list`/`alloc_object`; a failure returns `MISSING` with no exception
  pending and the trace exits through the allocation's snapshot, so the interpreter
  re-executes it and raises. Every allocating helper (`helpers::allocated`) drops only a
  `MemoryError` so; any other exception panics: a helper declines by checking its inputs
  and returning `MISSING` before it can raise (`range_new` on a zero step, `js_new_error`
  on an object message or a nonnumeric `Error.stackTraceLimit`), never by raising and clearing. Like every allocating helper call it is a GC point: the trace's
  live references are in spill slots or callee-saved registers, which the conservative scan of
  the native stack and registers covers (gc.md; the heap does not move).
- **Fast exits** (LuaJIT's hot-counted exit stubs): a trace is installed with only slow
  stubs. On the third counted slow hit of an eligible guard (earlier if `hotexit` is lower),
  `asm::{x64,arm64}::fast_exit` builds that exit's restore block separately in the same
  machine-code area. The block and stub patch are published together under one write guard.
  Cold hits count toward `hotexit` but do not arm caller stitches early. An
  unrepresentable block or full area leaves the slow handler in place without a flush.
  An entry guard and an exit that must run the root's anchor first cannot be promoted, nor
  an exit whose wide ints are big ints at that hit (its block would leave each time). The
  new block decrements its own counter, armed with the remaining hits to `hotexit` (RW
  memory owned by the trace, also while its generation is retired). It takes the slow path
  (the original stub's continuation, through
  `x2_jit_exit`) when it reaches zero or a trace poll bit is pending (the poll word's low
  byte, `Thread::TRACE_POLL_BITS`: not the collector's queued work, §10.5
  "Determinism"), else writes the snapshot's
  entries boxed into their slots, raises the high-water mark, publishes `th.pc`/`th.base` and
  returns `EXIT_CONTINUE` from the `x2_jit_enter` frame. A slow exit with a zero counter is
  hot (side-trace start) and re-arms the counter (`u32::MAX` when nothing can grow there,
  except at a side trace's own start when no chain can grow: the exits left until
  `UNLINK_START_EXITS`, §10.5).
  Both fast and slow exits use the caller's code for a cross-code return link's final
  snapshot (§14.1); equal word offsets in different code do not make it a root-anchor exit.
- Exit number `snapshots.len()` of every trace is its *step exit*: after a `CALLG` whose
  `x2_jit_step` left its driver, the trace leaves with the step's word in `x0`/`rax`, which
  `x2_jit_exit` returns unchanged (nothing restored, published or serviced). It counts as
  `Stats::step_exits`, not `exits`: a pending poll can make the step leave its driver, and
  measured runs read `exits` (§10.5 "Determinism").
- `enter` declines while inhibited, while a flush is pending, on the `--jit-stress` coin, or
  when `base + max_top` passes the stack end or `depth + max_frames` the recursion limit.
- `flush` unpatches every anchor and clears penalties; machine code and traces are freed at
  once, or when the outermost running entry returns (a flush from Python called by a trace).
- Roots: each trace's code object and its `roots` (embedded constants).
- Options from `VmConfig`: `jit`, `jit_stress`, `jit_dump` (`trace`: stderr lines prefixed
  `[jit]`; `ir`, `asm`, `bc`: listings to stdout, below), `jit_perf` (profiler hooks, below),
  `jit_hotloop`, `jit_maxmcode`; `deopt_seed` seeds the engine's random numbers. `jit::install(vm)` registers an engine when `jit` or
  `jit_stress` is set (the `x2` command calls it after start-up). `Engine::stats()` counts
  trips, starts, aborts, blacklisted anchors, installs, entries, declined entries, exits, hot
  exits and flushes.
- **Determinism.** No engine decision reads a clock: run profitability and short inner loops
  use the modelled run times above, recordings the count budgets, the trip window (§10.1) the
  bytes allocated so far. Two runs of a program
  (same seed, same options) print the same `--jit-dump=trace` sequence, but for machine-code
  sizes, which depend on the addresses constants load
  (`crates/cli/tests/jit_determinism.rs`). Nor does any decision read the collector's schedule.
  Trace code does not leave for the work a collection queues (`Thread::POLL_WEAKREF`:
  weak-reference callbacks, finalizers, C-API releases): loop and link `POLL`s
  and the fast exit blocks load only the poll word's low halfword (`Thread::TRACE_POLL_BITS`).
  The work runs at
  the interpreter's next poll or at the next slow exit (`x2_jit_exit` services every pending
  bit). Leaving for it changed the path: the run re-entered the trace at its start, whose
  peeled first iteration has other exits, hot counters and side traces than the loop body it
  interrupted (fuzz findings `n-x2-w48-192728074759517` and `n-x2-w48-113379044930494`: one
  entry more of a stitch or loop trace; the fuzzer ran both runs of a pair in a directory its
  other workers changed, and the import system's listing of the script's directory moved the
  collections). Work still queued when `QUEUES_DUE_COLLECTIONS` (4) collections have ended
  raises `Thread::POLL_QUEUES_DUE`, which trace code leaves for, so the memory the queues hold
  stays bounded (a C-API pending call from another thread raises it at once): a run of trace
  code across that many collections without an interpreter poll or a slow exit is the case
  left where the schedule reaches decisions. An exit taken only because a trace poll bit is
  pending (a fast exit block diverted to the handler with its hot count not run down to zero,
  a root loop's `POLL` at its header, or a linked tail's `LinkPoll` at the destination)
  restores, services the poll and counts nowhere (no entry, exit count, hot exit, retirement
  or modelled slow exit). Traces recorded under `--cpu-prof` take the sampler's request at
  their inlined frame changes without leaving at all (`PROF`, jit-ir.md §3.1): the run goes
  on. A fast exit block never diverts for a write barrier a collection
  armed: it calls the `barrier` helper itself (saving the call-clobbered registers its
  snapshot names) before writing. Neither do
  the slow exits of the Python the poll runs there (finalizers, callbacks, signal handlers,
  other threads) count in the measured run around it (`Engine::service_poll`,
  `serviced_exits`). After a loop or link `POLL` the exit handler jumps to the original
  destination's guarded entry in the same native frame: no interpreter anchor dispatch,
  `decline_once`, fast-slot debit or new measured run. If servicing the poll raises, the
  interpreter unwinds from the restored snapshot; if the source or destination is no longer
  active or the frame no longer qualifies, it resumes there instead. Finalizers,
  weak-reference callbacks, `gc.callbacks` and signal handlers do not run from a poll while a
  recording is in progress (the recorder would see their code): `VmThread::service_poll`
  holds them, like a forced GIL switch, until the first poll after it (at most
  `MAX_DEFERRED_SWITCHES` polls). When a
  collection is requested depends on what was allocated before, which a code-cache hit for an
  imported module changes (fuzz finding `n-x2-w22-98557030092698`: on x2-w22 a run with
  `X2_CODE_CACHE=0`, or with one ballast allocation at the start, decided differently). The
  test runs the program again with a ballast allocation that moves every collection, and a
  loop that drops suspended generators (finalizers) with pads that move its collections.

- **Listings** (`jit::listing`). With `--jit-dump=asm` or `bc`, or the profiler hooks on,
  the assembler records where each IR instruction's code starts (`asm::Input::marks`,
  `asm::Assembled::marks`), and every installed trace and baseline function gets a
  `Listing`: notes keyed by code offset (regions: cold paths, body, head, tail and exit
  handler call, exit stubs; for each snapshot its source line when it changes, its bytecode
  instruction (`compiler::write_instruction` over `vm::code::listing::CodeListing`) and
  `exit N: pc P`, a snapshot after the last instruction just before the tail; each IR
  instruction as `ir::dump` prints it, with host register names for the allocation). An
  instruction without code is noted where the next one with code starts. `--jit-dump=asm`
  prints each listing to stdout once the code is committed: `=== <title>: <bytes> bytes at
  <address>`, then the code disassembled by
  `isa` (the machine instruction codecs shared with Wasm, [ADR 0182](../adr/0182-native-instruction-codecs.md)).
  The listing marks embedded exit-block words and literals as data independently of decoding;
  undecodable input prints as `.word`/`.byte`. Notes are interleaved and branch targets named
  (`exit N`, `-> loop`, a runtime stub, an offset). `--jit-dump=bc` prints a code object's
  bytecode (the `--dump=bc` lines) before its first listing. Titles: `trace N loop|entry|stitch
  at <qualname> (<file>:<line>) pc P`, `trace N side of T/E at ...`, `baseline <qualname>
  (<file>:<line>)`. A trace keeps its listing (`Trace.listing`) once published, for the crash
  report.
- **Crash snapshot** (`jit::crash`, [ADR 0203](../adr/0203-crash-handler.md), never read by
  any decision). The `x2` crash handler takes `Snapshot::take(engine)` on the crashing
  thread (`try_borrow` only: a part borrowed mid-change is missing and `busy` says so): every
  region of generated code (trace bodies, promoted fast exits, baseline functions, baseline
  runtime stubs, current and retired generations) with its `--jit-dump` title, the traces and
  the engine's options, counters and recording. `find(pc)` maps a pc to its region,
  `next_exit()` to the exit a trace was heading for (the first branch to an exit stub at or
  after it), `word()` to the bytecode word baseline code runs; `Region::lines` lists a region
  as `--jit-dump=asm` does (the retained notes when there are any, else exit and stub names).
  `Place::caller(sp, fp, lr, innermost, read)` steps the native stack out of JIT code, which
  has no CFI: from `x2_jit_enter`'s frame (x29 on arm64; on x86-64, where traces allocate
  `rbp`, the spill base found by decoding forward and counting rsp's changes) to the Rust code
  that entered it, or past `x2_jit_enter_direct` to the threaded driver, and from a baseline
  activation to what its trampoline or direct entry returns to (`None` when it cannot tell).
- **Profiler hooks** (`jit::perf`, `--jit-perf[=jitdump|map|vtune]`, never read by any decision).
  `jitdump` (the default) writes `/tmp/jit-<pid>.dump` (Linux jitdump format, native byte
  order, timestamps from `CLOCK_UPTIME_RAW` on macOS and `CLOCK_MONOTONIC` elsewhere, the
  clocks samply and `perf record -k mono` use; on Linux the file's first page stays mapped
  executable so `perf inject -j` finds it): one `JIT_CODE_LOAD` per trace body (named by its
  title), each promoted exit (`trace N fast exit E at <qualname> (<file>:<line>) pc P`), each baseline function, and the
  baseline runtime stubs, one region each (`Trampoline: x2 runtime trampoline`,
  `Trampoline: x2 runtime transfer`, …); all but the stubs are preceded by a
  `JIT_CODE_DEBUG_INFO` mapping its addresses to lines of its listing file
  `/tmp/x2-jit-<pid>/<n>-<title>.txt` (the notes alone, one per line; code maps to the last
  note at its offset: its IR instruction, else its bytecode, else its region). Samply marker
  spans go to `/tmp/marker-<pid>.txt` (`start end name`): each recording from its start to its
  install (`record trace N: ...`) or abort (`abort at pc P: reason`), and each flush. `map`
  appends `start size name` lines to `/tmp/perf-<pid>.map` instead. `vtune`, the command line's
  default when `INTEL_JIT_PROFILER64` is set (VTune sets it in the processes it launches, so
  harness workers inherit it), loads the collector library it names as ittapi's
  `jitprofiling.c` does (`NotifyEvent`, then `Initialize`, which must report
  `iJIT_SAMPLING_ON`) and reports the same regions with
  `iJVM_EVENT_TYPE_METHOD_LOAD_FINISHED_V2`: module `x2-jit`, the title, and a line table into
  the same listing files (VTune's entries end their ranges); nothing without the library. A
  forked child reopens the files, and reloads the collector, under its own pid.

### 10.5.1 Several threads (docs/design/threads.md §7)

One engine serves every thread, touched only under the GIL. Each thread's `JitLocal` owns
its decline, redirect, inhibition and baseline execution words. The park/resume hooks account
for activations by generation without exchanging those words. Recording never spans a
handoff. Both tiers use TH for polling and recursion checks. Baseline hoists the shared
interpreter pointer for singleton loads; runtime helpers resolve the given block's context.


**Generations.** Machine code is counted per generation (the traces installed between two
flushes, `trace::Generation`): every entry counts in its trace's generation (`EntrySlot`'s
`running` and `flush_pending` point at the generation's `running` and `retired`, so the direct
entry stubs need nothing new), and `running` is the sum over the current and the retired
generations. A flush while entries of the current generation run retires it instead of waiting:
every way in from outside is closed first (root traces without a loop jump from their entry to
exit 0, side traces are unlinked), then its area, traces and exit counters move to a retired
list and a fresh area starts at once; exits of a retired trace restore and leave (nothing grows
from it or is patched into it), and a retired generation is unmapped when its count reaches 0
(`Engine::reap`, at trips, entries and returns of claimed entries). When a way in cannot be
closed, the flush waits for the entries (`flush_pending`), as before. A thread parked for long
inside a trace therefore pins only its own old generation; others keep compiling.
Patching (links, unpatched anchors, unlinked side traces, retirements) is allowed at any GIL
point: a parked thread sees it when it runs again, as a Python call from the same helper would.
No policy reads a clock (§10.5 "Determinism"), so GIL waits cannot distort it. Tested by `crates/cli/tests/jit_threads.rs`:
four threads under `--jit-stress --thread-stress --jit-maxmcode=1` (flushes while threads are
parked in traces) match the interpreter.

### 10.6 Tests

```sh
cargo test -p jit --lib                     # mcode W^X areas, penalties, boxing
cargo test -p jit --test crash              # crash snapshot: regions, next exit, listing,
                                            # unwinding trace and baseline frames
cargo test -p cli --test crash_report       # the crash report, minidump and JIT record
cargo test -p jit --test entry              # hand-assembled trace: both drivers, exits,
                                            # flush, step-reenter, deopt-stress,
                                            # cache-stats, jit-stress, settrace
arch -x86_64 cargo test -p jit --target x86_64-apple-darwin --test entry
```

### 10.7 Fast trace entry (LuaJIT `JFUNCF`/`JLOOP`)

Measured on fib (09:49): of the samples outside the trace, `Engine::enter`, `Engine::anchor`,
`anchor_step`, the anchor handler and `x2_jit_exit` take about 230 of 400; the trace
itself about 15. A function trace is entered once per call, so entering must be a handful of
instructions. Two steps:

**Step 1: no engine call on the hot entry path.** Every root trace has a
`vm::jit_api::EntrySlot` (`Trace::slot`, `#[repr(C)]`, boxed by the engine). It holds:
- the anchor pc and the machine-code entry;
- the trampoline `x2_jit_enter`;
- `extent` (`Trace::room`: the deepest snapshot, and for an entry trace `framesize + 4`) and
  `frames`;
- `untimed`, the entries left before the engine sees one again;
- whether it is an entry anchor, and an `entries` count;
- pointers to the generation’s `running` and `flush_pending` cells; the claim checks the actual thread’s decline state.

The code object points at it. `Code::jit_slot(pc)` finds a function-entry slot in
`Code::jit_entry`, and a loop slot in a per-code table (`Code::jit_loops`, one cell per
hot-counter slot, indexed like the loop counters; `EntrySlot::pc` is checked). The engine
publishes the slot at install (`publish_slot`; a colliding loop keeps the engine path), and
takes it off at retirement and before every flush frees anything.

A Rust callback into compiled JS can use the baseline function's `ENTER` even
when word zero is still counting toward a trace. A resumed JS coroutine or
generator instead enters at its saved instruction, with locals and the sent
value already restored. This applies to successive jobs in the persistent async
driver as well as a single `next()`. Neither route forces compilation or skips
an installed trace or an instrumented dispatch handler.

Both drivers' anchors in entering mode first try `jit_api::fast_enter`. It enters when all of
these hold:
- the slot exists, has `untimed > 0` and is not the declined anchor;
- `base + extent <= th.stack_end` and `th.depth + frames <= th.recursion_limit`.

It then:
1. counts down `untimed` and counts the entry;
2. for an entry anchor, does `ENTER`'s work (`jit_api::enter_frame`);
3. publishes `th.pc`/`th.base`, raises `running` and calls the trampoline;
4. lowers `running`, and frees a pending flush through `JitEngine::release_pending`.

Every other entry goes through `Engine::enter`: decline, stress, inhibition, statistics and
run measurement. `note_run` sets `untimed` to `UNTIMED_ENTRIES` after a window of mostly long runs
(never under `--jit-stress`). So the engine sees one measured window of `SHORT_RUN_MIN_ENTRIES`
entries per `UNTIMED_ENTRIES`, for loop and entry anchors alike. `stats.entries` counts only
engine entries; `Trace::all_entries` adds the slot's.

**Step 2: no trampoline call.** The threaded anchor, after the same checks and
bookkeeping as `fast_enter`, tail-calls (`become`) the shared stub `x2_jit_enter_direct`
(`EntrySlot::direct`, per ISA in `jit::entry`) with the handler's own arguments: the slot
pointer in place of `pc`. The `preserve_none` registers are:
- arm64: x20 pc, x21 base, x22 kbase, x23 dispatch, x24 th, x25 ins (checked against the
  release binary);
- x86-64: r12, r13, r14, r15, rdi, rsi.

The stub builds exactly `x2_jit_enter`'s frame, so fast exit blocks and the slow handler
leave it unchanged through the trampoline epilogue. It differs from the trampoline in what it
saves:
- the return-address slot holds `x2_jit_resume`;
- the saved-register slots hold the dispatch table, `th`, `&running` and the driver's return
  address;
- every other slot holds its register as the driver left it. `preserve_none` callers keep
  nothing in those registers, but the epilogue reloads every slot: an unwritten slot would
  hand the interpreter a stale stack word (an earlier trace's spill of an object), which stays
  a conservative root while nothing overwrites the register (on arm64 d8-d15, which
  interpreter code never writes). x86-64 has no other slot.

It raises `running` and branches to the trace. The epilogue's `ret` lands in
`x2_jit_resume`, which lowers `running`, puts the driver's return address back and jumps to
`vm::dispatch::jit_resume` (a handler-shaped `preserve_none` function, the exit word in the
`pc` argument). `jit_resume` dispatches the instruction at `th.pc`, unwinds through `raised`,
or returns the driver word. A pending flush is freed at the engine's next trip or entry.
The `match` driver keeps `fast_enter` (it cannot tail-call); a slot without `direct`
(`X2_JIT_NODIRECT`) is run through the trampoline by the threaded anchor (`run_claimed`), then
`jit_resume`.
Exits with inlined frames have fast blocks (above). `DownRec` (§14) lets a recursive return
continue in the trace instead of exiting.

Calls from a trace into another function's entry trace stay opaque (as in LuaJIT, which
inlines instead).

Entry traces are measured like loop traces: the short-run rule (§10.5) retires those whose
modelled runs do not pay for entering.

### 10.8 Projected async-generator results

A quickened positional call can start an exact JS coroutine in the caller's driver.
Its first suspension sets up the ordinary promise reaction; synchronous throws reject
the result and returned objects still undergo thenable adoption. The driver need not
publish a result promise before the call returns. If a primitive return is consumed
by the immediately following narrow `YIELD JS_AWAIT` with identical input, output and
call destination, the promise and empty job can both be skipped, but only in the
scheduler's coroutine job, with pristine promise operations, no pending work, poll
or observer. The check is made *after* the callee has run. Other cases return a real
promise and run the original await.

A trace records through such a call (`Recorder::push_eager_frame`, for the reference,
`this` method and `CALL_PY_EXACT` forms the interpreter starts in the driver; not while an
allocation observer is armed, guarded). The body is an inlined frame above the caller's,
as `resume_for_js_call` pushes it, the receiver and arguments bound from the window. Its
coroutine (slot 0, and the call window's saved word) is not made at the call: nothing reads
it while the body runs on the trace. Its first `YIELD JS_AWAIT` of an exact promise (type
guard) or a primitive (`JS_AWAITS_QUIETLY`) makes it (`JS_CORO_NEW`: running, image empty),
suspends it (`access::gen_suspend` of every slot below the live top, under a
`gen.image_capacity` guard) and `JS_ASYNC_SUSPENDED` makes and subscribes the driver
promise; its `RETURN` of a primitive or of an exact promise adopted without a `then`
lookup gives `JS_ASYNC_RETURNED`'s promise (the helper declines anything else before any
effect) and no coroutine ever exists. Neither helper runs guest code. Any other await or
return, and one inside a catch clause, ends the trace before the call. An exit inside the
body rebuilds its frame as a `GEN` frame with `INFO_JS_ASYNC_RESUMER` and links the
coroutine's handled-exception entry; a frame marker whose argument count is
`trace::EAGER_LAZY` has the exit make the coroutine first, with the sunk objects, and
write it to slot 0 and the saved word (`exit::restore` only: such a snapshot gets no fast
exit block and no link tail). A side trace starts in the body as in a function frame, its
coroutine still unmade when its parent's was. The immediately-awaited-return shortcut is
not taken on a trace.

The async driver can deliver a native generator's yielded item without creating an
iterator-result object. The compiler emits a `YIELD JS_AWAIT_NEXT_ITEM A, B` followed
by a one-word `JMP slow_unpack`. The ordinary job sends the full iterator result
to `B` and executes that jump; a projected-item job sends the raw item to `B` and
resumes after the jump. Completion and bailouts still use the ordinary unpacking
path, and the consumer's resumption still occupies its normal FIFO job.

For an exclusive `(await iterator.next()).value` temporary, the call protocol is
`CALL_METHOD dst …`, one-word `JMP ordinary_await_read`, then internal
`YIELD JS_AWAIT_CALL_ITEM A=dst, B=item` with its own one-word unpack jump. The
ordinary jump must branch forward past the internal yield and unpack jump to a
normal `YIELD JS_AWAIT A=dst`. It exists so a generic call or cache miss always
awaits the real return value, never treating it as an async-generator receiver.

Only a guarded native `next()` cache hit can skip the ordinary jump. The marker
certifies that the call result has no other reader, including on exceptional
paths. Quickening checks the canonical sequence and destination once and caches
the result at the call site. Each hit still checks that the current frame is
scheduler-owned. Adjacency and an idle host alone are insufficient: callbacks
may run inside the same drain without owning the scheduler continuation. A
marked call admitted by these checks uses the same internal direct request as
a projected `for await` step.

The persistent job driver starts an idle producer in its vacated frame when the
producer fits. It can also hand a primitive result straight to the consumer when
the consumer's delivery would be the next job. Pending work, observable promise
operations, tracing, and frames that do not fit retain the general scheduling
path. An elided implicit await can execute its adjacent value yield directly;
suspension still uses the value yield's resume PC, live slots, and send slot.
The request records whether the consumer has a projected continuation, not whether
it may run immediately. Delivery checks the live scheduler state after the producer
has run. A direct handoff retains the persistent frame's native caller, return PC
and flags; the allocating fallback republishes the caller and rebuilds that linkage.
The baseline tier can perform that same handoff at a narrow projected request or an
implicit primitive await immediately followed by its value yield. It uses the effective
yield's verified live top, send slot and resume PC. A hit swaps two job frames at the same
depth and transfers through the PC map. A poll, observer, materialized frame, pending
registration or scheduler miss leaves the original instruction intact for the generic step.
A zero-argument `CALL_METHOD_NATIVE` to the builtin `next` can enter this transfer
directly at its verified projection marker. The original callee, aux and receiver
version guards still apply, as do the idle producer and live scheduler checks. A miss
retries the original method call before any result or request has been written.

The trace recorder uses the same canonical marker decoder and checks the exact
builtin identity before typed lowering. A marked call ends the trace before the
call so the interpreter can check scheduler ownership and the live request
guards. Unmarked calls can still use the typed native entry.

### 10.9 Script-side introspection (ADR 0204)

Python `_jit` and JavaScript `x2:jit` (over `internal:jit`) expose the same natives.
Names and record keys below use Python spelling; JavaScript uses camelCase except for
string values, which do not change. Python dicts, lists and tuples, `bytes` and `str` map
to JavaScript plain objects, arrays, `Uint8Array` and strings. `None` maps to `null`.
Arguments are positional; omission, `None`, `null` and `undefined` select defaults for
optional positions. A code argument can be a code object, a Python or JavaScript function,
or a bound method. PCs are bytecode word offsets, not byte offsets.

The modules exist even without an engine. `enabled()` and `tiers()` still answer; every
other JIT call raises `RuntimeError("no JIT engine")`. Engine borrow conflicts raise
`RuntimeError("engine busy")`. In JavaScript, runtime and lookup faults are `Error`,
value faults are `RangeError`, and type faults are `TypeError` (Python `LookupError`,
`ValueError` and `TypeError` for the latter three fault kinds). Existing guest exceptions
propagate unchanged.

#### Reading

| Function | Result |
|---|---|
| `enabled()` | Whether a JIT engine is installed. |
| `tiers()` | `{jit, baseline}`: which compiled tiers are enabled. |
| `stats()` | `loop_trips`, `entry_trips`, `starts`, `aborts`, `blacklisted`, `installed`, `entries`, `declined`, `exits`, `step_exits`, `hot_exits`, `retired`, `side_starts`, `flushes`, `invalidated`, `links_moved`, `links_cut` (the engine's counters), plus `mcode_used`, `mcode_limit` (bytes) and `traces` (the current generation's trace count). |
| `options()` | The options record below. |
| `traces()`, `trace(id)`, `traces_of(fn)`, `trace_at(fn, pc)` | Enumerate traces, look up a trace by id, list traces of a code object, or look up its trace at a word offset. Results use `Trace` handles and include traces of retained retired generations. |
| `baseline(fn)` | `None` without a record; otherwise `address`, `bytes` (machine code), `map` (machine-code offset per word, zero for none), `hot`, `pool`, `generic` (words run as generic steps with their opcodes), `misses`, `recompiles`, `reentry`. |
| `tier(fn)` | The tier for the next call: `"interp"`, `"baseline"` or `"trace"` (entry anchored). |
| `tier_here()` | The caller's tier now: `"trace N"` if a native trace activation has the caller as its root or an inlined frame, `"baseline"` if the baseline tier has a running activation and the caller's code has a record, otherwise `"interp"`. |
| `disasm(data, address=0)` | Host-ISA decoding of the bytes: `(offset, length, text, target)` per instruction. |
| `events()` | Drain queued events in order (see below). |

`Trace` is sealed and holds an id and generation, not a trace reference. Operations
resolve the handle against the live or retired generation; a handle from a freed
generation raises `LookupError`. Properties: `id`, `kind` (`loop`, `entry`, `stitch`,
`side`), `code`, `anchor` (PC), `parent` (`(trace, exit)` or `None`), `title` (the
`--jit-dump` title), `retired`.

| Method | Result |
|---|---|
| `info()` | `entries` (slow entries), `fast_entries`, `runs`, `timed`, `bytes`, `address`, `entry`, `link` (`loop`, `stop`, `return`, `call`, `stitch`, `job`, `root`), `floor`, `max_top`, `max_frames`, `root` (tree root id), `self_link`, `recursive`, `int_slots`, `carried_slots`. |
| `exits()` | One record per exit: `exit`, `pc`, `kind`, `count`, `side` (linked side trace id, zero for none), `aborts`, `depth` (inlined frames), `sunk`, `stores`, `fast` (promoted). |
| `ir(plain=False)` | Retained pre-assembly IR text; `plain` selects the form before loop optimisation. Raises if unavailable. |
| `mcode()` | A copy of the machine code: body, stubs and data. |
| `layout()` | `start`, `entry`, `loop`, `stubs`, `data` offsets and `stride` (exit-stub stride). |
| `listing()` | Retained `(offset, kind, text)` notes. Kinds: `region`, `source`, `bytecode`, `ir`. Raises if unavailable. |
| `disasm()` | `(offset, length, text, target)` per instruction, with branch targets named as in the dump (`exit 12`, `-> loop`). |
| `render()` | Trace text in `--jit-dump=asm` format; requires the retained listing. |
| `flush()` | Permanently retire this trace, cutting its links as for a dead-end root. |
| `reinstall(text)` | Replace a root trace with edited IR (see below). |

#### Control and options

| Function | Effect |
|---|---|
| `on(fn)`, `off(fn)` | Clear or set `JitPolicy::NO_TRACE`; `off` also retires the traces anchored in the code. |
| `no_inline(fn, flag=True)` | Set or clear `JitPolicy::NO_INLINE`. |
| `trip(fn)`, `trip_loop(fn, pc)` | Trip the next `ENTER` or the next back edge to loop header `pc`. |
| `flush(fn=None)` | With a code argument, permanently retire its anchored traces; with a function, also invalidate traces that registered the function as a dependency (ADR 0085). Without an argument, flush every trace and unpatch every anchor. |
| `compile_baseline(fn)`, `drop_baseline(fn)` | Prepare the code and compile as for an interpreted caller, bypassing the cost verdict; or drop the baseline record and slot. |
| `opt(*switches)` | Apply the switches below atomically and return the `options()` record. |
| `dump(kinds)` | Set the print bits as `--jit-dump` would; `""` disables printing. |
| `retain(kinds)` | Set retention for subsequent installations without printing: `ir` keeps pre-assembly and plain IR; `asm` keeps the annotated listing. `""` clears retention. |
| `attach(callback, kinds=...)`, `detach(callback)` | Register a callback for comma-separated event kinds (defaults below), or remove the callback. |
| `capture(fn, pc=None, install=False)`, `captured()`, `install_ir(trace, text)` | Capture a recording or replace a trace (see below). |

The options record contains `hotloop`, `hotexit`, `maxmcode` (MiB), `stress`, `seed`,
`dump`, `retain`, the pass flags, and every knob. `dump` and `retain` are comma-joined
kind strings ordered `ir,asm,bc,trace` (`""` for none). Unset numeric knobs are `None`.

- `+pass` enables and `-pass` disables `fold`, `cse`, `abc`, `fwd` or `dse`.
- `knob` sets and `-knob` clears `noside`, `noentry`, `nofast`, `noframeside`, `nosunkside`,
  `nonest`, `noinline`, `nosink`, `nopair`, `vec`, `noelide`, `nostitch`, `nodirect`,
  `noreclink` or `nodeps`. `-sink` sets `nosink`; `+sink` clears it.
- `name=N` sets `hotloop`, `hotexit`, `tracemax`, `sidemax`, `skiptrace`, `fastmax`,
  `callgmax`, `short_nanos`, `ir_picos`, `trip_window` or `maxmcode` (1–128 MiB). The `stress_seed` knob and the
  `stress` and `seed` options are reported but not set by `opt`.

A bad switch raises `ValueError` and changes nothing. New recordings take the new switches;
the new `hotloop` is used when counters rearm. Installed traces stay installed: flush to
re-record. A later retention request cannot recover IR or listing data omitted when a trace
was installed. Flush, `off`, reinstall, capture and baseline compile/drop abort any active
recording with reason `introspection` before changing engine state.

#### Events

The first `events()` call or attached hook enables capture. While enabled, each line through
`Engine::dump_trace` queues a record even if not printed. Every ordinary record contains
`kind` (the event kind) and `text` (without `[jit] `), with additional fields as below.
The `trace_kind` field describes the recording or trace, not the event kind.

| Kind | Additional fields |
|---|---|
| `start` | `code`, `pc`, `trace_kind` (`loop`, `entry`, `side`), `parent` (`(trace, exit)` or `None`) |
| `abort` | `code`, `pc`, `reason`, `penalty`, `blacklisted` |
| `install` | `trace`, `trace_kind`, `code`, `pc`, `exits`, `bytes`, `link` |
| `exit` | `trace`, `exit`, `count` (hot exit), `side_started` |
| `retire` | `trace`, `reason`, `permanent` |
| `flush` | `reason`, `traces` |
| `baseline` | `code`, `words`, `bytes`, `cost`, `saving`, `generic` (`(pc, opcode-name)` pairs) |
| `note` | None; lines that do not fall into the seven structured kinds. |

The queue holds 4096 events; overflow discards the oldest and is reported once as
`{kind: "dropped", count: N}` before the remaining records. The default hook kinds are
`"start,abort,install,exit,retire,flush,baseline"`; explicitly supplied kinds can also include
`note` and `dropped`. `events()` drains all kinds.
`POLL_INTROSPECT` is outside `TRACE_POLL_BITS`: delivery alone does not force a trace exit.
`VmThread::service_poll` delivers records one at a time on the producing thread at its next
poll or slow exit, deferred while recording, like finalizers. A callback exception propagates
from that poll as a signal handler's exception does.

#### Capturing and replacing IR

`capture(fn, pc=None, install=False)` arms the entry or specified loop header and trips its
counter. The next recording at that anchor stores its finished IR and metadata in the
capture slot. With `install=False` it does not install: the engine neither counts nor
penalises the synthetic `captured` abort. With `install=True` it also installs normally.
`captured()` returns and clears `{ir, plain, link, loop_error, max_top, max_frames}`, or
`{abort: reason}` if recording failed, or `None` if no result is ready.

`Trace.reinstall(text)` and `install_ir(trace, text)` parse edited IR for a root trace.
Parse errors include a line number. The checks reject new `KOBJ`/`KPTR`/`KVAL` payloads
outside the original roots and embedded pointers, invalid operand references, snapshots
outside the frame extent and a last snapshot incompatible with the link. Invalid input
raises `ValueError` before replacement. Installation reuses the original anchor, roots,
extent and link, retires the live trace and returns the new `Trace`; the replacement
adopts prior links as in §10.5. An assembly failure raises `RuntimeError` with its reason,
leaves the old trace retired and lets the anchor record again on a trip. Side-trace
reinstall is not supported.

#### Invariants

- **Determinism.** JIT decisions do not read retained reports, the event queue, capture
  results or counter samples. Explicit control operations and option changes take effect
  as such. `--jit-dump=trace` remains deterministic for the same script (§10.5).
- **No engine callback.** Guest callbacks run at `service_poll`, between instructions,
  not inside a trip, recording, installation or flush.
- **Handles are ids.** No `Rc<Trace>` crosses into a guest object; the payload has no GC edge.
- **No panic on borrow conflicts.** Use `try_borrow`/`try_borrow_mut` for engine `RefCell`s;
  return `engine busy` on conflict.
- **GC.** Build reports through `rt` in G1–G4 order ([objects-api.md](objects-api.md) §6),
  with engine state unborrowed. Copy machine-code bytes out before guest allocation;
  never hold an engine borrow across allocation, a guest call or another engine method.
- **Threads.** The engine belongs to the interpreter. The GIL serialises module calls;
  events are delivered on the producing thread. Linux performance counters are per thread.
- **Experiments, not validated transformations.** Edited IR and bytecode can miscompile or
  crash even if they pass the checks. The crash report identifies the code (ADR 0203).
  Bytecode and counters are specified in [builtins.md](builtins.md#_x2-x2-native-introspection-adrs-0031-and-0204).

## 11. The trace recorder (`jit::record`, ADR 0061)

`record::TraceRecorder` is the engine's `TraceCompiler` and the recording dispatch state's
`RecordSink`. A hot loop's `start` checks the anchor (a loop, `OPTIMIZED` code, live sets
available) and creates a `record::Recorder`. It then calls `vm.jit_recording_changed()`.
Every instruction of the loop frame is then recorded in two halves:

- **`before`** decodes the canonical instruction into `record::Insn` (`op`, `form`, `a b c d
  sd x`, `pc`, `next`). It reads operands from the slots as they are before the instruction
  and emits the instruction's loads and type guards.
- **`after`** sees the outcome (control's next pc, the written slot) and emits what depends on
  it: the branch guard in the observed direction, `ADDOV` or `CALLG` by whether the result
  stayed an immediate int, comparison results as constants.

Instructions that run while the recorded one executes (Python under a native call's nested
driver) are not recorded.

**Counters.** `d[k] += 1` (`GET_ITEM`, `IADDVK 1`, `SET_ITEM` of one dict and key) and
`d[k] = d.get(k, 0) + 1` (`CALL_METHOD dict.get` with a literal `0`, `ADDVK 1`, `SET_ITEM`)
record as one step, of an int or exact str key, when the receiver stores with the base dict
slot. An existing immediate count in an ordinary unwatched table records as one guarded
`DPROBE`/load, `ADDOV` and store (the inline hit). A receiver whose missing key counts as
zero without Python (`defaultdict(int)`'s native `__missing__` with a counter body, a Python
`__missing__` that only returns `0` such as `Counter`'s, or the `get` default) guards its type
version and the hook (the native definition, or the Python function's version) and has two
more forms, each one call through `trace_native_direct`:
- a subscription (`d[k] += 1`) whose key the recording found missing records the miss
  arm (`dict::insert_counter_one`: one inserted and returned, `UNBOUND` with nothing
  changed for a present key) and a guard that it missed, flagged as a `dict.get` miss
  guard: a table the loop filled when it was recorded and counts into later exits before
  the subscription on its hits, and when that turns hot the loop is recorded again with the
  hit inlined. Inside an inner loop of the recording (an exit there splits a flattened
  nest), where the instruction refused the inline hit, and for `d.get(k, 0) + 1`, the
  counter body instead;
- the counter body (`dict::increment_counter`: the existing immediate int plus one, or one
  inserted, stored; the new count), hit and miss alike, with no guard on which.
The inline hit's guards for such a receiver share one snapshot flagged `SNAP_SPECULATED`, so
when misses make them hot the instruction is refused like a speculated divisor and records
the counter body from then on. A body that declines (a value that is not an immediate int or
whose successor is not, a key needing Python, a watched or template table, a changed default
factory) exits before the subscription with nothing changed.
An exact dict's `d[k] += 1` has only the inline hit: its miss raises.

`next(it)` of an exact `zip` or `enumerate` over leaf iterators can materialize the
row directly. Sources (including finite or infinite exact `itertools.repeat`) are
guarded before any advances. Aliased zip sources or overriding iterators replay the
normal call; a direct `next` never writes the `ITER_NEXT` fused-unpack targets.

**Per-opcode modules.** `control.rs` and `arith.rs` handle these rows of
jit-ir.md §3.5:
- moves and constants, checked locals, `JMP`;
- `BR_TRUE`/`BR_FALSE`/`NOT`/`BOOL` truth tests;
- `BR_CMP_*`;
- arithmetic in all forms, unary operators, value comparisons and `is`.

`access.rs`, `calls.rs`, `iter.rs`, `generic.rs` and `crate::helpers` handle
globals, attributes, items, cells, `UNPACK`, calls, iterators and the `CALLG` fallback. Every
module is `fn(&mut Recorder, &Insn) -> RecResult<()>`, run in `before`.

**`Recorder` API** for the modules:

| Method | Does |
|---|---|
| `emit(op, t, op1, op2) -> RecResult<IrRef>` | Through `opt::Opt` (FOLD/CSE). A guard type takes the snapshot first; an `ERRCHK` takes a snapshot of its own (same state) and the next guard another. Folded away gives `IrRef(0)`; a guard that always fails aborts `guard always fails`. |
| `guard(op, a, b)` | A guard compare. |
| `snap()`, `sync_snap(pc)` | The instruction's pre-state snapshot, taken once; a `SNAP_SYNC` snapshot after `CALLG`. |
| `get(slot)`, `get_val(slot)` | Typed read (guarded `SLOAD`, or `UNBOX` of a `val`; `True`/`False`/`None` read as constants after an exact-value guard). Pass-through read (unguarded `val` `SLOAD`). |
| `set(slot, r)` | Slot write. |
| `forget_slots()` | Forget every slot after `CALLG`. |
| `value(slot)` | The runtime value before the instruction. |
| `constant(value)` | A constant of the value's precise type. |
| `kobj(value)` | A heap constant, rooted while recording and in `Finished::roots`. |
| `kint`, `kflt`, `ki64`, `kval`, `boxed(r)` | Constants; `r` boxed to `val`. |
| `note_generic()` | The instruction runs through `CALLG`; `after` calls `generic::after`. |
| `push_frame(function, window, nargs)` | Enters the inlined frame of the Python call being recorded (jit-ir.md §5.7); called last by `calls`. |
| `inlined_function()` | The `KOBJ` of the current inlined frame's function (`None` in the loop frame). |
| `st()`, `code()`, `pc_ptr(pc)`, `depth()`, `baseslot()` | The instruction's handler state, the frame's code, word addresses, inline depth (0 in the loop frame), the frame's base slot. |

A module emits an instruction's guards before its slot writes. Every guard of one bytecode
instruction shares the snapshot of the state before it (the slots the trace changed that
are live at the pc; an unmodified `SLOAD` of its own slot is left out).

**Ending.** The recording starts with snapshot 0 at the header (nothing changed). Control
back at the header in the loop frame closes the trace: the loop snapshot at the header (the
state after one iteration), then the loop optimisation (§12). When it fails, the trace stays
plain: `POLL` follows the loop snapshot, and the trace exits to the header. The recording
aborts with one of these reasons:
`exception`, `loop frame left`, `left the loop`, `inner loop`, `call into Python`,
`nested driver`, `trace too long` (`MAX_INSTRUCTIONS` = 1000, or the IR is full),
`coroutine operation`, `function trace`, `code without OPTIMIZED`, `guard always fails`,
`branch outcome mismatch`, `exception left the handler`, `call outcome mismatch`,
`iterator outcome mismatch`, `loop unroll limit`; for calls, `call too deep`, `recursion`, `call needs the full binder`,
`callee without OPTIMIZED`, `unbound slot in an inlined frame`, `generic instruction in an
inlined frame`; for side traces, `side trace starts at a compiled loop`; and from the engine (`TraceCompiler::abort`) `nested interpreter
entry` (native code re-entering the interpreter while recording).

**Side traces.** A `TraceStart` with `parent` (an exit of trace `parent.trace`, `anchor` = the
exit's resume pc in the innermost frame's code) records a side trace. An exit with inlined
frames hands them over virtual, as LuaJIT does: the head stores the parent's value entries
(inlined frames' slots included, BASE-relative) and writes no frame headers; `TraceStart::base`
is the loop frame's BASE, and the recorder seeds its frame stack from the parent snapshot's
`frames` (`Recorder::seed_frames`), so the side trace returns from them in the trace and
normally ends back in the loop frame. A frame running a closure the parent did not make
constant loads it from the frame's function slot; when the parent sank that closure
(`NEWFUNC`), the head materialises it there first. Only the root's entry checks room: installing a side
trace (or a trace linking into another) widens the root's extent by its own and its link
target's (`X2_JIT_NOFRAMESIDE` turns side traces from exits with frames off). Its `IrBuf` gets the parent's trace and
exit numbers. It has no loop range, no `LOOP` and no loop optimisation. A `RETURN` of its own frame ends it the same way (a final
snapshot at the `RETURN`, which the interpreter then runs). It records through loops
that have no trace, back edges included (at most `LOOP_UNROLL` = 15 back edges per loop header, then
`loop unroll limit`), and closes at the first compiled one (an anchor byte, normally the loop it
left; LuaJIT `rec_loop_interp`) or at its start pc again. The anchor of a stitch trace outside
loop headers (the continuation of a call or a return, reached by falling into it) closes no
recording: side, entry and stitch recordings run through it to their frame's `RETURN`, next
call or loop header, instead of writing every live value back for the continuation to load
and guard again (`Recorder::continuation`, ADR 0162). At a closing anchor the final snapshot
is the state before that instruction, and the trace ends through it. A side recording whose
first instruction is an anchor aborts (`side trace starts at a compiled loop`). For both kinds
of recording, `before` never records an anchor byte: a root's own header closes it, and any
other anchor ends it with `inner loop`.

**Short inner loops.** A root loop recording records through the anchor of an inner loop
reached by a back edge, unrolling it up to `LOOP_UNROLL` back edges per header, instead of
aborting with `inner loop`. This applies when the inner loop is known to be short: either
`Engine::unroll_inner` (blacklisted, retired as short, or it left its recorded iteration), or
`Engine::short_inner_trace` (its live trace averages a few iterations per entry), or the
`ITER_NEXT` that took the back edge has an iterator with few enough items left to fit the
unroll limit (`iter::remaining`: range, list and tuple iterators, `enumerate`, `zip`). That last
rule also holds for the loops of a function the recording inlines (plain function frames, no
inlined consumer or generator; ADR 0161): a nest of short loops in a callee is unrolled into
the calling loop's trace. The recording
dispatch runs the anchor's saved instruction for it, as for armed stitch anchors.

**Loops of inlined callees in side, entry and continuation recordings.** Such a recording runs
the first `OUTER_LOOP_UNROLL` (2) passes of an untraced loop of an inlined callee even when the
engine does not know it to be short yet (`short_untraced`), and those passes do not end the
recording at a `LoopLink` callee either (a callee with loops and an entry trace; its
`LOOP_LINK_BUDGET` and `LOOP_LINK_TOTAL` instruction budgets still apply). The recording is
made once, usually before the loop's own recordings show it short: `isBlankNewline(next)`
returns from its first pass on a text line, and ending before the call (or linking into the
callee's entry trace, whose return reaches the caller's loop latch, where no continuation is
armed) left the rest of blockTokens' body to the interpreter after every blank line. A loop
that runs on ends the recording as before at its third pass.

**Ending before a call inside inlined frames.** A side trace that starts inside inlined frames
has no loop-frame call to end before (`stitch`). A plain call (`CALL`, `CALL_METHOD`,
`CALL_KW`, no constructor) that such a recording makes inside inlined frames keeps the state
before the callee's frame (`CallPoint`); a failure deeper inside the callee (a loop it cannot
record through: `new CodeRuns(src)` under lexToNested's side traces) rolls back to the
innermost one still valid and ends the trace there, the caller frames written back and the
interpreter making the call (`Recorder::close_before_call`), instead of giving the side trace
up.

**Strip groups.** A root loop recording at its own header with a counted latch at least four
trips from its bound (`Recorder::trip_distance`) records up to `STRIP_GROUP` = 4 iterations
before closing; the loop optimisation then copies the whole group as the body. A recording
holding an exact-int operation a fused region could take (`opt::bigfuse::records_fusable`)
closes after one iteration: limb loops dwarf what a group saves, and a body with one copy of
each region is what lets that copy write into its dead earlier results (jit-ir.md §2.1). The group holds
a whole number of periods of the recorded iterations' paths (`strip_admits`: an FNV hash of
the instruction addresses after the header, per iteration; the period is the shortest one the
paths repeat with). A body with a branch on `i & 1` records two iterations, or four, never
three: with three the body's first copy expects the parity of the pre-roll's first iteration
and fails at every entry. The group grows to the next multiple of the period when every
iteration but its last fits `STRIP_BUDGET` = 48 instructions at the recorded average; a group
not yet a whole number of periods completes within twice that.

**Exhausted iterators.** `iter::iter_next` records the outcome it finds. On exhaustion it
emits the guards that prove it and sets `Pending::IterEnd`; control must then fall through.
In a root recording that leaves the loop (`left the loop`); a side recording continues in the
outer loop.

**Fused `for a, b in ...` loops** start at header+1 (§7): the fused `ITER_NEXT` continues
past the `UNPACK` at its target, at the start pc, which closes the loop as usual. `after`
accepts that `next` as the loop's continuation. A root recording that started at the
`UNPACK` header itself (the loop tripped while its `ITER_NEXT` was still unquickened, which
never fuses) and whose own latch then fuses past that header stops with `FUSED_HEADER`: no
trace anchored at the header would be entered. The engine charges no penalty and arms
header+1 to trip at the next back edge, where the fused loop records.

**Calls that cannot be recorded through.** If a loop-frame call cannot be recorded through,
the trace ends before it (`Link::Stitch(next)`, §15). This covers a callee that cannot be
inlined, and anything unrecordable inside its inlined callee. The IR, the inlined frames and
the slot writes since the call's start are rolled back. The final snapshot is the state
before the call, and the tail exits to the interpreter there. A loop-frame generator step
that cannot be inlined (a nested generator, a generator with a frame object) ends the trace
before its `ITER_NEXT` the same way; the interpreter steps the generator. A root loop of
resumable code that a native consumer does not feed ends before a `YIELD` of its own frame the
same way: the tail exits to the interpreter, which suspends the generator; a path that does
not yield stays a loop. A `SEND` over an exact list or tuple iterator is recorded
(`iter::send`), any other ends the trace before it. Continuation
recordings (`AnchorKind::Stitch`) start at the anchor's saved instruction and end like entry
traces: at a loop header (`Stop`), at the frame's `RETURN` (`Return`), or at the next stitch
point (`Stitch`). Any recording records through an armed stitch anchor (one without a trace)
as its saved instruction.

**Fused fresh copies.** A loop-frame instruction that makes a fresh copy (a slice of an exact
sequence) records it with `Recorder::set_fresh`. (A `range(…)` call fused with the `GET_ITER`
after it, with one or two immediate int arguments, is a virtual range iterator: `NEWITER` of
kind 2, ADR 0161.) The next loop-frame instruction that emits
IR may fuse with it (`take_fresh`, then `fuse_previous`), under three conditions: it is the
copy's only user, no other register holds the copy, and the copy's register is dead from
there on (live sets). The producer's IR is rolled back. The consumer records one operation
with the producer's slot map and pc, so its exits run the whole group again; nothing in it is
observable. Registers that the instructions in between wrote are kept. Fusions chain:
`seq[a:b][::-1]` becomes one reversed copy, and `l[a:b] = l[a:b][::-1]` (same list, same
bound refs) becomes an in-place reverse of the range. A str concatenation (`a + ":"`) fuses
with the next `+` of up to four parts into one `str_build` (`a + ":" + b + "!"`: one
allocation); the next `+` reads its right operand only after the fusion check (its load or
unbox guard would be IR emitted since the producer): the ref its register holds when that
predates the producer (a `val` is fine: `str_build` checks each part's kind), or the register
read again at the producer's start when the trace never touched it.

**Decoded producer groups.** A producer whose consumer is a fixed number of instructions
ahead registers a candidate only after decoding that straight-line shape and proving every
register written on the way a dying temporary; the consumer, at the expected pc, instruction
count and `CALLG` count, rolls the group back and records one replacement whose exits resume
at the producer (a trace that stops earlier keeps the real producers): `len(s.split())`,
`sep.join(s.split(old))`, `len(s.encode())`, `x.lower() == y.lower()` (`case_eq`) and
`s[a:b] == t` / `len(s[a:b])` (`slice_use`), with the JS equivalents (jit-ir.md, "Access, iteration
and call lowerings"). A fused equality guards its observed outcome itself, so the comparison's own
outcome guard, which would exit with the dropped temporaries unwritten, is left empty.

**Join plan.** A root loop that joins a list (Python `sep.join(xs)`, JS `xs.join(sep)`) its
frame holds unchanged across iterations records one identity compare of the items against
those recorded (`LIST_ITEMS_MATCH`) and a `NEWSTR` of the result joined at recording, not
the join; content-only uses of that result (`count`, split lengths, JS case conversions)
fold to constants or further `NEWSTR`s. Any change of an item, the length or the separator
exits at the join call (jit-ir.md, "Join plan").

**JS prototype walks** (`record/js.rs` `chain_property`). A JS property read or method lookup
with a constant key walks the receiver's prototype chain at recording, at most eight
objects, each exact JS dict storage: a metadata-free receiver behind its own dict guards, a
`JsProtoDict`'s next object behind a live `dict.prototype` identity guard, and rooted
prototypes that carry descriptor metadata (builtin prototypes, `Object.defineProperty`
targets) behind the keys versions of their storage and descriptor table
(`access::guard_descriptor_table`). The table pins a `[[Prototype]]` override too
(Generator.prototype's %IteratorPrototype%, an exact dict given one by
`Object.setPrototypeOf`): setting the prototype re-versions the storage, so the walk follows
the recorded override with no guard of its own. On an exact `JsProtoDict`, ordinary and
compact allocations keep the prototype at the same trailing-field offset, even after
materialization. The trace reloads the link rather than assuming its value from the
shape; an unbound or null link ends the walk. Anything else (an accessor, a dynamic key
on descriptor storage) is the generic step.

**Generator bodies** (jit-ir.md §5.8). `iter::iter_next` on an exact generator checks
`Recorder::can_push_gen()` and emits `access::gen_frame_guards`, then calls
`Recorder::push_gen_frame(g, value)`. A quickened `CALL_NATIVE` that the interpreter resumes
in its driver is recorded the same way (`calls::call`): `next(g)`, with `g` in the call's B,
and `step()` for a `method-wrapper` of `generator.__next__` (`step = g.__next__`), whose
generator is read from the wrapper behind its exact-type and `__func__` guards
(`calls::step_receiver`: `method.self`, typed `obj`). So are the `CALL_METHOD`s the
interpreter resumes in its driver (`calls::call_method`, the generator in B, the callee
identity guarded): a quickened `CALL_METHOD_NATIVE` of Python `g.__next__()` or `g.send(x)`
(the `GENERATOR_STEP` plan, caches.md), and a JS `g.next()` or `g.next(v)` of the pristine
`Generator.prototype.next` on a generator whose code has no handlers
(`generator::resume_js_next`). A seeded side trace finds that generator the same way
(`seed_generators`: the callee slot B-2 of a call without arguments, else B).
- The body is recorded as an innermost frame whose slots are the object's image: reads are
  `access::gen_slot` + `ALOAD` + `UNBOX`. The send slot reads `None`, a JS step's
  `undefined`, or a method call's argument (`g.send(x)`, `g.next(v)`). Its `ITER_NEXT`
  checkpoint is kept.
- The body's own back edges are followed (`LOOP_UNROLL`).
- Its `YIELD` suspends the object (`access::gen_suspend` with the changed slots live at the
  `YIELD`) and hands the item to the consumer's A; a JS `g.next()` gets a virtual
  `{ value, done: false }` (`fixed_dict::new`), built before the suspension.
- Its `RETURN` finishes the object as `retire` does (`gen.image_top = 0`, `gen.state =
  Finished`), leaves the body and goes on as `deliver` does: a `SEND`'s A gets the value and
  control is at its jump target; an `ITER_NEXT` is exhausted, A unwritten; a JS `g.next()`'s
  A gets `{ value, done: true }`; a return to `next(g)` or a Python method call (which raise
  `StopIteration`) ends the recording (`Recorder::gen_return`). Not under a handler. The body's handled-exception entry is empty
  there: a resumed body whose code has handlers guards it empty on entry (`FLOAD gen.exc` ==
  `None`, `Recorder::guard_gen_exc_empty`; the recording ends for an object suspended inside
  an `except` clause), and the body runs with the entry unlinked.
- `CALLG` ends the recording. A `YIELD` under a handler (in a try body) is recorded when the
  body's running frame holds no handled exception at recording (not inside an `except`
  clause) and the body did not start before the recording (a side trace's seeded body): the
  object is registered for finalization as `suspend` does (`gen.flags` guarded to have
  `FINALIZER_REGISTERED`, else the `gen_register` helper). A raising helper in the body is a
  raise exit through a running snapshot without function frames (ADR 0117 slice 3). A Python call is
  inlined as a function frame above the body (ADR 0117): its snapshots are running snapshots
  (jit-ir.md §5.8), whose exits push the bodies as the running frames their consumers'
  resumes push. A call that needs a link (recursion, a callee with loops) from bodies an exit
  can push ends the trace with its call or up-recursion link, which `compile` turns into the
  last snapshot's exit when that snapshot has generator markers (the link tail writes function
  frames only): the exit pushes the bodies and the callee's frame, the interpreter enters the
  callee and its traces take over. Native reads of a generator's state (`gi_running`, ...)
  end the recording, a raising helper in the callee is recorded. A `SEND` into an `athrow()`
  /`aclose()` awaitable is the interpreter's step (`CALLG`) in the loop frame and ends the
  recording in an inlined frame. Generators and coroutines are treated alike (an exact
  `generator` or `coroutine`, its type guarded by the code's family); an async generator
  stepped by an `asend` awaitable takes no calls.
- **Fresh objects.** A `CALL` of an exact resumable function with exactly its plain
  positional parameters is `gen_new` (row 71) plus the arguments stored into the image and
  `OBAR` (`calls::new_generator`); a body the trace enters later reads them from the slot map
  (`Recorder::note_fresh_gen`). `GET_ITER` of an exact generator is the object itself.

**Side traces inside generator bodies (step C).** An exit inside inlined generator bodies
(markers `G1 … Gk`, jit-ir.md §5.8) grows a side trace that starts at the exit pc inside `Gk`
with the generator chain kept virtual, the way §5.9 keeps function frames: no restore, no
interpreter between the parent exit and the side trace. (Step B, the side trace recorded after
the full restore at the consumer's `ITER_NEXT`, stays for the exits step C refuses.)
- **Which exits.** Any trace's guard exit whose snapshot has generator markers, no `SINK`
  entry and no wide int, and whose records form one chain (each `Gi.suspend` equals
  `G(i+1).resume`: no generator that the trace already yielded out of is in the snapshot).
- **Start (engine).** `TraceStart { anchor: G1.resume, parent: Some(exit), seed_generators:
  true }`. The recording runs after the exit's full restore, so the interpreter re-executes the
  consumer's `ITER_NEXT`/`SEND` and resumes the chain down to `Gk` at the exit pc. An exit the
  rule above refuses keeps step B (`restore_side`, fast-tail link).
- **Catch-up (recorder).** `Recorder::seed_frames` seeds the function frames (§5.9), then one
  generator frame per marker, outermost first: `generator` = `G1`: `SLOAD` of the consuming
  instruction's B in the consumer's frame; `G(i+1)`: `ALOAD` of `Gi`'s image slot B of its
  consuming instruction (`gen_slot`); `ret_pc` = the marker's `resume`, `ret_dst` = that
  instruction's A, `caller_*` = the consumer's state; the slot map of every body starts
  empty, so body slots load from the image. Until the interpreter reaches `Gk`'s exit pc, each
  instruction it runs must be the next consuming instruction of the chain (`G1.resume` in the
  consumer, then `G(i+1).resume` in `Gi`); it is skipped, and the frame base it runs on becomes
  `caller_base` of the next seeded frame. The same instruction seen again in the same frame (a
  consuming instruction that quickens itself re-dispatches in its new form) is skipped again.
  Anything else aborts (`generator chain moved: …`). At the
  exit pc recording starts in `Gk` with `cur_base` = its interpreter frame and the loop
  frame's depth unchanged (generator markers count no depth). Snapshot 0 is taken there: at
  the exit pc in `Gk`, with every seeded marker, so an exit before the first body instruction
  still suspends each generator at its marker's pc.
- **Recording.** As in pushed bodies: snapshots repeat every live marker with its word-2
  `resume` unchanged; a `YIELD` pops the innermost seeded frame through `gen_suspend` (its
  changed live slots, pc, yield pc, image top, state, barrier) and hands the item to the
  consumer's `ret_dst`; new bodies may be pushed below the seeded ones (`can_push_gen`, `NE`
  guards against every seeded generator ref). The trace ends where a side trace ends (an anchor
  of the loop frame, normally the root's header, `Link::Stop`).
- **Head (arm64 and x64).** Entered by a branch from the patched parent exit with
  the parent's registers. It stores the loop and function-frame entries as §5.9 first; the
  generator records come last, each in order: raise `gen.image_top` to at least the record's
  `image_top`, then box and store each slot entry into `image[slot]`. After all records, the
  write barrier per generator object: an inline test of its header's watch bit, the helper
  called only when armed. The side trace inherits no register from the head (its body loads
  every value from the stack or the images), so only `BASE` and `TH` must survive the call.
  Nothing else: `gen.pc`, `gen.yield_pc`, `gen.send_slot`, `gen.state`,
  `th.pc`/`th.base`/`th.depth` stay as they are.
- **Install.** The exit is patched (`link_exit`; its fast exit block is bypassed);
  `Input::parent` is the whole snapshot, generator records included. Generator markers add no
  room and no depth to the root's entry check. Seeded side traces count toward both of the
  root's side-trace budgets.
- **Exits of a seeded side trace** are ordinary generator exits (full restore by markers) and
  grow seeded side traces of their own.

**Generator object invariants** (every trace, every exit). These make a virtual generator
chain indistinguishable from the interpreter's whenever the interpreter or the collector can
look:
- *Running flag.* An inlined or seeded generator is never on the value stack and its
  `gen.state` stays `Suspended` (`gi_running` false) while a trace runs its body: nothing in a
  body can observe it (calls, `CALLG` and `ERRCHK` helpers end the recording there; helpers
  whose only failure needs the interpreter return a sentinel with nothing pending and exit to
  re-execute the instruction, `NEW_ITER`).
- *Send slot.* `gen.send_slot` is the suspending `YIELD`'s B after a recorded `YIELD` (as
  `suspend` sets it) and `NO_SEND_SLOT` after an exit's synthetic suspension; entering a body
  guards it (`FLOAD gen.send_slot`), since both kinds of suspension can share a pc.
- *Function.* A body reads its globals and free variables through its object's own function
  (`FLOAD gen.func`): only the code is guarded, and each evaluation of a generator's `def` or
  expression makes another closure.
- *Suspended pc.* `gen.pc`/`gen.yield_pc` change only at a recorded `YIELD` (`gen_suspend`) and
  at an exit (restore step 2). Between them they hold the pc of the generator's last real
  suspension, which the trace that entered the body guarded; a seeded side trace inherits that
  guard from its parent and writes neither field at its head.
- *Frame image.* Image slots may lag behind the trace's values only between the trace's entry
  into a body and that body's `YIELD` or an exit; each exit writes every changed live slot of
  every marker, each head writes its parent's.
- *Image extent before allocation.* The collector scans an image up to `gen.image_top`: any
  path that stores image slots (`gen_suspend`, restore step 1, a step-C head) raises
  `gen.image_top` first, before any allocation can follow. Values held only in registers or
  spill slots across an allocation are found by the conservative scan of the trace's frame.
- *Value stack above the frame top.* A collection fills the value stack above the running
  frame's top with `None` (rule F1). Inlined function frames above the loop frame's top hold
  their values only until the next allocation: a side trace `SLOAD`s every live inherited slot
  at its entry, before anything that can allocate, and never reads such a slot from memory
  later. Generator frames live in their images and are not subject to F1.

**Generator recursion (nqueens, ADR 0092).** `yield from` a fresh generator of the same code
(`solutions` recursing per board row, 1.0 M generators, 10.8 M loop iterations, 1.0 M
delegations per run) cannot be inlined: the recursion is unbounded. Its loop at the
generator's own header is a root loop trace of the non-fed generator frame. Three links keep
the recursion in machine code with real `GEN` frames:
- **Call link** (`Link::GenCall(id)`). A loop-frame `SEND` enters a fresh (`Created`)
  generator of the loop frame's own code (inlined body: `ENTER`, `RESUME`, the prologue).
  When the body reaches a loop header with a live trace `id` (`Recorder::gen_call_target`),
  the recording closes there (`close_gen_call`): the object is suspended at the header as an
  exit would leave it (every image slot below the header's live top stored, slots above the
  parameters the body never wrote `UNBOUND`; pc and yield pc the header, no send slot), then
  `gen_push` (row 72, `vm::generator::push_traced`) pushes it as the `SEND`'s `GEN` frame
  exactly as `resume_in_driver` does (image copied, header, state `Running`, handled entry
  linked, `th.depth` counted, `th.base` = the new frame). It checks room for the target's
  extent and the recursion limit for the target's inlined frames; on failure it does nothing
  and its `NE 0` guard exits inside the body (the interpreter re-executes the `SEND` and
  raises the overflow in the resumed frame's language there). The last snapshot is the
  loop frame's state at the `SEND`; the tail writes it relative to the old BASE, loads
  `BASE := th.base` and jumps to `id`
  (`Input::rebase`). Not under `X2_JIT_NORECLINK`.
- **Return link from a `GEN` frame** (§14.1 item 3). A side trace reaching the `RETURN` of a
  generator frame resumed by a Python `SEND` (info flags 0) links into the trace at the
  `SEND`'s jump target in the caller: guards on the return word, the info word, the caller's
  base and function and `gen.frame == None`, then `gen_retire` (row 73: `finish_object`), then
  the `DownRec` tail (result into the `SEND`'s A, `th.depth -= 1`, `BASE -= 8k`).
- **Continuation.** The engine arms that jump target as a stitch point (`return_continuation`
  for `Gen` frames resumed by `SEND`); its stitch trace (the code after the `yield from`, up to
  the loop header) closes into the loop trace.
Side traces of non-fed generator code are started (they close at the loop anchor or link as
above). A side or continuation recording of such a frame that reaches its `YIELD` or would
stitch before a call or generator step aborts (`generator fragment`): before these links the
fragments made the tree 5% slower than the interpreter. A frame fed by a native consumer (`INFO_FEED_RESUMER`) has no
fragments: its side and continuation traces are `fed` (the fed guard at their start, `YIELD`
through `feed_yield`) and run on to the loop anchor (json_encode's `quote(key) + ":"` after
the call in `",".join(...)`).

**Exceptions caught in the loop frame.** An instruction of the loop frame that raises,
where a handler of the loop frame covers it, is recorded again as `CALLG`. The step raises and
unwinds to the handler, as the interpreter did. When control is at the handler, the step's
boundary is recorded (`generic::after`: a `SNAP_SYNC` snapshot and the `th.pc`/`th.base`
guards fixed to the handler), and recording continues in the handler. The handler's own
instructions are recorded natively:
- `EXC_ENTER` and `EXC_LEAVE` are the `exc_swap` and `exc_set` helpers on the thread's
  handled-exception top;
- `EXC_MATCH` against one class guards the exception's exact type and the class's identity, and
  writes the constant outcome.

A `RAISE` of an exception instance or class (no cause) inside inlined callees, where the loop
frame's call is covered by a handler and no inlined frame has one, stays in the trace
(`Recorder::raise_through`). A class is raised only when its call runs no Python (metatype
`type`, a direct constructor): its identity and version are guarded and `NEW_DIRECT` builds
the instance. Each inlined frame's `nlocals` slots go into one tuple, the copy
the unwinder would take for its traceback entry (ADR 0075). A frame traced by code rather
than function identity puts its live function before those slots; the constant shape marks
that position instead of retaining the exemplar function. The `raise_through` helper
(`vm::unwind::raise_through_shared`, `vm::traceback::new_entry_detached_at`) copies the tuple
into one list the entries share (each at its start, as one unwinding's slot copies), builds
the entries, writes the exception's traceback once and adds the loop frame's entry. These still abort and stitch the call: a frame with cells or a
locals mapping (unless elided), a continuation or generator frame, a cause, and a handler in
an inlined frame. An operation
of the loop frame that the recorder proves raising (`raise_natively`) builds the exception
natively, and a `RAISE` of an instance or such a class in the loop frame
(`Recorder::raise_here`) guards it as above. The `raise_caught` helper
(`vm::unwind::raise_caught`) then does what `RAISE` and the unwinder do in the loop frame:
- implicit chaining;
- the loop frame's traceback entry, with its frame object.

Recording continues at the handler with its `exc_dst` written, where the interpreter's
unwinding must land. While tracing is active the helper gives `UNBOUND` with nothing done; its
guard then exits before the instruction. An uncovered raise aborts with `exception`; landing
anywhere but the handler aborts with `exception left the handler`.

**Percent formatting.** Constant exact-str `%` templates can use `str_plan` with literal pieces,
`%%`, exact-str `%s` and compact numeric formats. The recorder checks positional arity and guards
each exact argument kind. A tuple built in the trace supplies its initialising item refs directly
and sinks when it has no other uses. Cases needing the general percent protocol (including
mapping keys, `*`, count mismatches, and results whose identity the plan cannot preserve) keep
the existing helper or interpreter path.

**Pure runs (f-strings).** A `FORMAT_VALUE` of an int, float or exact str whose spec is a
trace constant (or absent) records `format_spec` with the spec parsed into one word at record
time, and starts a pure run (`Recorder::begin_run`) unless one is going: until it ends every
snapshot is the state before that instruction, so an exit runs the whole run again in the
interpreter. The run lasts while the loop-frame instructions only write registers from
constants or exact builtin values (`Recorder::continues_run`: constant loads, `MOVE`, forward
`JMP`/`BR_TRUE`/`BR_FALSE`, the binary `VV`/`VK`/`KV` operators, `FORMAT_VALUE`, `BUILD_STR`)
and nothing steps through the interpreter; `BUILD_STR` ends it. There, a part that is the
result of a `format_spec` call of the run used by nothing else is dropped with its call and
formatted in place by `str_plan`, so `f"{i}:{i * 2:>8}|{s}"` is one allocation.

**Pure runs (JavaScript arithmetic).** In JavaScript code a loop-frame instruction that keeps
a run going also starts one (`Recorder::starts_run`) when it is a `JS_BINOP`/`JS_BINOP_K` of
ints, a `LOAD_CELL` or a `JS_LOAD_METHOD` the run admits (float arithmetic starts none: its
exits keep their resume points, whose side traces the site budget counts apart). JavaScript runs also admit
`LOAD_CELL`, a `JS_GET_ELEM` of an int key from a Number typed array, and a string's
`charCodeAt`/`codePointAt` (its `JS_LOAD_METHOD` and its `CALL_METHOD` with no argument or a
primitive one) besides `padStart`/`padEnd`; a store, a call or a backward branch ends it. So
`total += table[s.charCodeAt(last - k) * 6 + 5]` keeps one snapshot from the subtraction
on: an exit there computes the expression again, and the tagged temporaries (`last - k`,
the scaled code) that only snapshots held are dead.

When the only computation on the formatted string is builtin `len`, supported exact fields
can contribute code-point lengths instead of rendered text. A named local still denotes the
formatted string: an exit that exposes it must reconstruct its value from that iteration's
fields, not the length or the previous iteration's text. Unsupported formats use the normal
formatting path.

When the plan holds constant strs, exact-str fields, and format words of exact strs or ungrouped
immediate ints, builtin `len` of its result is computed in the trace
(`format_length::inline_length`: the constants' total plus each field's `str.length`, capped by a
precision, or an int's digit count from a table indexed by its magnitude's leading zeros plus
its sign and base prefix, each raised to the field's width), with no helper call; a grouped int
field leaves the length to `str_plan_len`. A plan result then read only by exits keeps no call
either (`specialize`, `lower_unmeasured`): it becomes a `VSTR` the exits materialise, and its
refusal guard requires the heap's allocation-observer flag clear (tracemalloc sets it), so
`len(f"{i}:{i * 2:>8}|{s}")` allocates no string. (JavaScript templates join
surrogate pairs across parts and are built by `str_build`, never a plan.)

When both arms of a forward branch load same-type constants into the same slot, an exact
immediate-int test can select the original constant by index. The recorder removes the
outcome guard only after the observed arm reaches the join; the condition's type guards
remain. Alternating suffixes such as `{'x' if i & 1 else 'y'}` then share one loop trace
without changing how user-defined truth tests or formatting execute.

**Constructing JavaScript errors.** A trace can build a registered native Error class when
its guarded constructor only allocates and it inherits Error's initializer and the ordinary
exception `args` descriptor. For a primitive message it initializes `args` directly from the
coerced string. Its own property table has the same insertion order as the generic constructor:
optional non-enumerable `message`, then the private captured stack. The key layout is shared,
but the values and property descriptors of each Error are independently mutable. The current
numeric stack limit applies at construction, including to inlined frames; formatting still
happens on the first read. An allocation observer, callback-taking coercion, or non-plain
stack limit declines the helper before observable work. Throwing the result uses the ordinary
caught-raise path, including its traceback and implicit chaining, unless the throw is elided
(below). Outside a trace `new` of such a class with at most a primitive message builds the
same instance through the same constructor (`js_runtime::globals::new_plain_error`; vm.md §8
"JavaScript errors in the interpreter"). Its descriptor table is a literal of one entry,
which deleting `message` empties in place (`objects::dict::set_metadata`). `new C(…)` of a
JS class extending `Error` inlines `C`'s constructor like any class plan, its receiver from
the exception allocator (`js_new_exception`, at most three arguments); `super(message)`
reaching `Error`'s initializer is the leaf `js_init_error` (the same prepared properties,
the virtual frames' locations first in the captured stack), and a store adding a plain own
property to the error (`this.name = …`) the leaf `js_add_error_property`. Both decline with
nothing done (an existing instance dict or own key, an object message, a chain the
interpreter's store proof does not cover; vm.md §8 "JavaScript errors in the interpreter").

**Elided exceptions** (`X2_JIT_NOELIDE` turns them off). A raise caught by a loop-frame
handler needs no exception object, traceback, chaining or handled-exception swap when nothing
can observe them before the handler's `EXC_LEAVE`. Elided raises:
- one recorded natively in the loop frame (`raise_natively`: a dict miss, `next()` of an
  exhausted iterator);
- a `RAISE` in the loop frame or through inlined frames (as above: no handler, `finally` or
  `with` in them) of a class whose call only allocates (`objects::exceptions::allocates_only`:
  a builtin exception's `__new__` and `BaseException.__init__`) and which has no `__del__`
  (`record::calls::droppable_exception`: the instance's finalizer must run, so it is built);
- a `RAISE` of an instance the instruction right before constructed that way (`NEW_DIRECT`,
  `Recorder::constructed_exception`, the same class condition) into the raised register, which
  nothing else holds (in the loop frame that register must be dead at the handler). The
  construction is rolled back with the raise.

`Recorder::elidable` checks the handler on its bytecode
from its target to its `EXC_LEAVE`, which must restore the register its `EXC_ENTER` saved and
be followed by the `JMP` that closes an `except` clause (`leaves_handler`): a `finally` or
cleanup handler, whose `EXC_LEAVE` is followed by the `RERAISE` of the exception, is never
elided, in the loop frame or through inlined frames, so the raise takes the native path and
the cleanup runs with the real exception.
The handler may hold only these instructions:
- `EXC_ENTER` installing the exception register;
- one `EXC_MATCH` of it, followed by the `BR_FALSE` on its result (the matched path is
  followed);
- `NOP`, constant and global loads, `MOVE`, and arithmetic and comparison operations that
  read neither the exception register nor the saved one.

With no `as` (the name is a register read) and no bare `raise`, the exception never reaches a
name, `sys.exception()`, a traceback reader or a later raise's `__context__`.

The recorder then records the raise's guards only: `access::raised_by` builds nothing, a raised
class gets its identity and version guards (and neither `raise_caught`, `raise_through` nor
`exc_swap`/`exc_set` is recorded). `EXC_MATCH` guards the class's identity and writes the
constant outcome. Until `EXC_LEAVE`, every snapshot is the raising instruction's (or the
dropped construction's `CALL`), with the slot map from before it, in the frame it ran in: the
snapshot (`SnapParts`) is computed at the raise, before the inlined frames are left, so an exit
rebuilds them. An exit anywhere in the handler, a guard of a global load or an overflow,
therefore resumes at the raising instruction with the state before it: the interpreter raises
the exception there itself, unwinds and runs the handler. Every instruction recorded in the
window is checked again (`Elided::unobserving`: the list above, plus `BR_TRUE`/`BR_FALSE` on
other registers and forward `JMP`s to a later `except` clause); anything else, a recorded step
(`CALLG`) or an inlined call aborts the recording (`elided exception observed`), and so does a
raise inside the window, which would chain to the exception. The recorder notes the handler of
such a recording (`Recorder::observed`, by its address, for every later recording): a raise
caught there is recorded natively from then on, so the anchor is recorded again without the
elision instead of being given up until it is blacklisted. Tracing and
monitoring stop traces from being entered (the engine inhibits them), and the handler runs no
call that could switch them on.

**Elided JavaScript throws** (`Recorder::js_elidable`). `throw new E(message)` in the loop
frame or through inlined frames, of a registered Error class the trace constructs
(`js_new_error`) from a primitive message, is elided with its construction when the `catch`
clause that takes it cannot observe the error. The construction is dropped only when it runs
no code (`js_runtime::trace_error_droppable`: no finalizer, `Error.stackTraceLimit` a plain
number, both fixed by the class version the construction guards); the message's kind is then
guarded, since no helper is left to decline an object, and the window starts with the
allocation-observer check the helper makes.

A `catch` clause differs from an `except` clause: it always calls `JsUnwrapExc` on the
exception and usually binds the result, a local. The scan follows the one path the thrown
error takes from the handler's target to its `EXC_LEAVE`, knowing the error itself (the
interpreter has built it when the `RAISE` is recorded). On that path:
- `MOVE` and the `JsUnwrapExc` call (the identity for an exact Error instance) may copy it;
- `instanceof` against a class in a register the path loaded as a constant or a global may
  test it: the two classes fix the outcome (`js_runtime::instance_of_type`), and the
  `JS_BR_TRUTHY` (or `JS_UNARY` `!`) on that outcome is followed;
- constant, global and cell loads, `CLEAR`, forward `JMP`s and `JS_BINOP`, `JS_BINOP_K` and
  `JS_UNARY` on registers holding neither the error nor the saved handled exception may run;
- at `EXC_LEAVE` no register live from there on may still hold the error. A parameter is a
  local, which is always live: the TypeScript compiler empties it (`CLEAR`) on every way out
  of its clause, where the binding goes out of scope.

Outside an elided window the recorder lowers a `catch` clause's `JsUnwrapExc` call to the
identity under a guard of the exception's class: for an exact Error instance, and for an
instance of a type the interpreter has seen caught as it is (`js_runtime::unwrap_quick`, a
class extending `Error`), under that class's version too, which alone decides the answer.
The clause's reads of the error's own data (`e.message`, `e.name` stored by its
constructor) lower to the class guard and the `JS_NATIVE_DATA` leaf (caches.md "Own data of
native receivers").

Any other instruction, and a branch on anything but such an outcome, leaves the throw
unelided: a clause that reads a property of the error, stores it, calls with it, rethrows it,
captures the parameter in a closure, or writes a captured variable.

The window is recorded as an `except` clause's is, with every snapshot the dropped
construction's `CALL`. No IR value stands for the error: while the handler is recorded the
interpreter runs it underneath, so a register holds the error when its value is that object
(`Recorder::js_unobserving` rejects any other read of such a register, and of the saved one).
`instanceof` of it records the class-side guards only (the right operand's identity and
version, the `Symbol.hasInstance` tables), the error's exact class being what the dropped
construction guarded. At `EXC_LEAVE` the frame's registers are checked against the live set
again.

**Bound clauses that read only `args`** (`Recorder::args_elidable`). A raise through inlined
frames of an instance the instruction right before constructed natively (as above), caught by a
loop-frame `except E as name:` clause that, besides the instructions above, only binds the name
(`MOVE name, exc`), reads `name.args` (or `exc.args`, `LOAD_ATTR … args`), indexes those args
(`GET_ITEM_K`) and ends with `EXC_LEAVE`, `LOAD_NONE name`, `DELETE_LOCAL name` and the closing
`JMP` (`leaves_bound_handler`), keeps the construction and drops the rest of the raise
(traceback, frames, `__context__`, the handled-exception swap): the object goes to the clause's
`exc_dst`, nothing else holds it, and the name is deleted when the clause ends, so what was
dropped is never read (exceptions_hot's `except Signal as error: total += error.args[0]`). The
window rules are as above (`Elided::unobserving` admits exactly the instructions the scan
admitted, `Bound::admitted`); at `EXC_LEAVE` the `exc_dst` register returns to `None`.

**Generator steps.** `ITER_NEXT` over a generator whose body cannot be inlined (generator
frames below) stops the recording (`call into Python`): resuming it would be a nested
interpreter activation. Only coroutine instructions in the trace's own frame abort otherwise.

**Inlined calls** follow jit-ir.md §5.7. `before`/`after` track the current frame: its code,
live sets, BASE, slot-map base and previous instruction. `th.depth` must equal the loop
frame's plus the inline depth.

The native array algorithms that create a result cache only the ordinary array
species proof: an exact array without own property storage, the current
`Array.prototype.constructor` slot (keys version plus live value), and the builtin
constructor version under which its own species getter was intrinsic. A user accessor
is never probed by calling it to decide which algorithm to use; the generic algorithm
gets to observe it once.

**Callback-taking builtins.** A large traversal with a direct JS callback can enter a
private, self-hosted loop instead of calling a new VM driver for every element. Its native
builtin still owns validation, iterator/species selection, and setup/writeback. Array
iteration and comparator sort, live Map/Set `forEach`, and repeated functional replacements
use separate kernels. The selector keeps short, observed, exotic and explicit-`thisArg`
calls on the native path. The callback factory, caller, and prototype methods are not
special-cased by name in the recorder.

The default-species filter writer appends the value captured before the predicate
to a private dense array; its length is the sole output cursor. Only accepted
values grow the backing. The trace guards spare capacity before storing the slot,
publishing the new length and issuing the usual list barrier, even if the writer
grew during recording. A miss resumes at the writer, not the predicate; a growth
side trace may call the allocating writer. Neither the guard nor the store depends
on the identity of a previous invocation's result.

A callback whose whole body is `return x OP y` over its two parameters is classified
before that selection, from its instructions even when it has never run (a function still
held as source is classified once a call has compiled it), and stays native while no
`sys.settrace` function is active. A comparator `a - b` or `b - a` over immediate ints and
floats without `NaN` and without holes is a numeric sort of the storage itself: of the
receiver for `sort` when it has no holes and no attribute lock, of the private copy
otherwise. Ints use the counting or unstable sort of Python's `list.sort` (equal ints are
indistinguishable); numbers that can compare equal with different representations (`0` and
`-0`, an int and its float) use a stable sort. A `NaN`, `undefined` or any other value
leaves the comparator to the timsort. `reduce` and `reduceRight` apply such a body in one
loop over an array without holes for as long as the operation needs no call, without
boxing the sums of `+` over immediate ints, and hand the exact index and accumulator to the
calling loop at the first element that does.

For a prepared comparator consisting only of `return a.f - b.f` (or reversed
operands), native timsort can compare two own numeric data values directly.
The reads must require no getter, proxy trap, inherited lookup or coercion,
neither number may be NaN, and tracing must be inactive. Otherwise timsort
invokes that comparison normally, in the same order, on the original operands.

A prepared callback whose whole body is `return x OP c` or `return c OP x`, where `x` is
its first parameter (or one property `x.name` of it) and `c` a variable captured from an
enclosing scope (`id => id === wanted`, `item => item.id !== wanted`), is evaluated
natively by every builtin calling it through the shared callback (`find`, `some`,
`every`, `filter`, `map`, …): the captured cell is read at each call, `x.name` only as
an own data property of an exact dict, and the operation only when it needs no user
code. An unset binding, accessor, inherited or missing property, coercion or an active
`sys.settrace` function makes that one call enter the function normally.

Array, Map, Set, String and RegExp string iterator instances inherit from distinct
mutable ECMAScript prototype objects. Typed and ordinary array iterators share
`%ArrayIteratorPrototype%`. When acquiring a public iterator record, a fast native
step is valid only for the original `next`; guards check the live data-property
value, not just a table layout. An existing record keeps the method already read.
A record (spread, `Array.from`, destructuring, a `for…of` the interpreter cannot hand the
raw generator) whose once-read `next` is the pristine `Generator.prototype.next` on a
generator object resumes that generator directly: it skips the fresh `{ value, done }`
result, whose own data properties no code can observe before the step reads them. A later
patch of `next` does not reach the record; early exit still reads and calls the live `return`.
Stepping a captured array values iterator guards only that its list has no hole
(`JS_HOLES`): named properties, a prototype override and write restrictions on the array
leave its own element reads unchanged.
For a direct `map.keys().next()` or corresponding Set call, the named-property cache and
trace guard the iterator's exact class, no own-property or prototype override, and the
prototype's keys. An ordinary overwrite preserves the slot: its live function must
match the branded `next` of that receiver before the trace may step the collection.
For the adjacent `.keys().next().value` or `.values().next().value` chain on an exact
Map or Set, the recorder keeps both allocations until it reaches the property read.
If all intermediate registers die there, the trace retains the producer's lookup,
callee and table guards, checks the heap's allocation-observer flag and the branded
prototype `next` data slot and definition, then reads the first live key or value
(`js_table_first`). The chain may sit in an inlined callee (a method such as an LRU's
`put`); its three instructions must all record in that frame. A fresh iterator cannot have been shadowed or reparented, and the
branded step creates a result with its own `value`, including `undefined` on exhaustion.
Replacement guards resume at the producer call with its original call window. An
escaping iterator/result, `entries()` pair, or incomplete chain stays materialized.
The internal cursor used by Map/Set `forEach` is **not** such a record and never
consults the public prototype's `next`.

The loop's index or live cursor, current item, output and callback are ordinary frame
values. The recorder inlines an eligible callback into that loop; a guard inside the
callback restores both frames, not the original builtin call. A replacement's result
is coerced before the next invocation. Private kernels are loaded separately from
user-importable library modules, never consult a user-overridden callback `.call`,
and do not contribute frames to `Error.stackTraceLimit`.

Callback loop PCs are private to a `(builtin, caller Code, caller PC, callback Code)`
specialization. Kernel bodies receive the live callback value, never a cached closure.
Sort also specializes its helper functions: its comparison loops live in the run
detector, gallops and merges, not just in `sortValues`. Caller and callback tables use
weak identity keys. A site with more than two live callback codes sends additional
callbacks through the native driver; one-off medium traversals and large/looping
callbacks likewise avoid compiling unamortized driver code.
A leaf driver whose callback itself has call sites waits for one observed traversal:
its frame size cannot bound its callees' cold initialization. Large call-free callbacks
remain eligible immediately. On a reused site a fresh single-loop driver counts the
already observed backedges towards its first root recording; otherwise a callee's
return can install a stitch inside that loop before its own counter ever trips.

The result writer in `map`/`filter` has its own guarded intrinsic. A contiguous
result index records the ordinary list append (store, length, barrier), without
a native call that invalidates unrelated guards at every iteration. The leaf
still defines its own element without consulting inherited setters. A hole/gap,
capacity exit or malformed index resumes at the writer with the computed value:
the callback is not repeated.

A `find`, `findIndex`, `findLast`, `findLastIndex`, `some`, `every`, `forEach`,
`map` or `filter` call with one callback, on an array of at most `WINDOW_MAX` (12)
items, runs the trusted window body (`findIn` … `filterIn` in `callback-array.ts`)
inside another recording, so the trace unrolls its loop and inlines the callback.
The bodies' code has `JitPolicy::BOUNDED_LOOPS`: side, entry and stitch recordings
unroll its counted loop too, so a call over an array of another length continues in
a side trace instead of stopping at the loop header. A `map` or `filter` result
starts with room for the whole traversal (`newResult`): in a trace an emptied
`NEWLIST` of the guarded length, which sinks when only its length is read. A callback
the trace made (`NEWFUNC`) and passed in needs no code guard while no Python ran
since: it stays sunk. The call still guards the resolved native, the actual receiver
and the callback's code, and at every execution `js_runtime::can_trace_window`'s
conditions: the length bound; for `map` and `filter` the default species (the array
has no own properties, `Array.prototype`'s keys and its `constructor` entry are as
recorded and that is `Array` at its recorded version); no allocation observer, tracing
function, CPU profiler or stack sampler (`js_runtime::window_observers`: bytes and a
pointer word the trace reads), no pending trace poll and room for the body's frames
below the recursion limit. A species the recording cannot prove keeps the
`js_can_window` call.
Only the recording driver substitutes the prepared guest function in the original
method window; other calls continue through the public native. The callback runs
normally, including its reads, writes and abrupt completion. On an interior exit the
ordinary frame and the visited element recover the exact remaining work even if the
callback changed the array.

The same calls with a callback whose whole body returns a literal or one of its
arguments (`js_runtime::pure_call`: `() => 0`, `x => x`, `(_, i) => i`), with or
without a `thisArg`, run neither the callback nor a window body, whatever the array's
length, and so do `reduce`, `reduceRight` and `flatMap` with such a callback, the typed
array methods (`forEach`, `map`, `filter`, `some`, `every`, `find*`, `reduce`,
`reduceRight`) and `Array.from(source, callback)` on `Array`. The trace guards the
resolved native, the callback's code and no tracing function; for an `Array.prototype`
method an array without holes or own properties and the default species for `map`,
`filter` and `flatMap` (as above); for `Array.from` the receiver. It then answers an
array's `forEach` with `undefined` and the others with one `js_pure_call` call, so a
callback the trace made stays sunk. That helper checks what the trace leaves to it (a
typed receiver in bounds with the builtin species, a `map` storing no object; a source
`Array.from` reads without code: an array without holes under the builtin iteration, or
a plain object without elements or `@@iterator` whose own `length` is a number; nested
arrays `flatMap` flattens without code) and declines with `UNBOUND` before any effect,
which the trace guards. On an array of at most `WINDOW_MAX` items the window body is
recorded instead of a window method, except for `forEach`: it inlines to less than that
helper call.

After two trial invocations the runtime looks for a live closed kernel loop containing
an inlined frame for the callback; a bridge or an unrelated loop does not count.
Existing slow/fast trace-entry counters detect repeated returns to the dispatcher.
An unproductive specialization yields future invocations to the native path; productive
ones are sampled again every sixteen invocations. Selection never replays an element,
times guest code, or performs shadow invocations.

Captures read and written by different closures can alias. The recorder can guard the
two live cells distinct when the recording observed a store through one and a load through
the other. This lets a loop hoist the unaffected capture without requiring either closure
to have the same identity on its next call.

A compiled JS call to a resolved member (computed or private, including computed `super`)
stages the target, its receiver, and then its arguments for the internal `JsReferenceCall`.
It does not read `target.call` or `target.apply`. A linked simple JS target enters the
ordinary guest frame in that same window, skipping the receiver for a function that ignores
`this`, filling missing parameters with `undefined` and dropping extras. The recorder uses
the same window offset and guards the live target's code. A spread stages the expanded
argument list (without target or receiver) in the third slot for `JsReferenceApply`, which
routes through `with_list_arguments` and `call_this` without building a positional tuple.
Proxies, complex binders and instrumented calls retain the language's `call_this` path.
An explicit `f.call(thisArg, ...args)` with a positional method window uses the
same binding only after ordinary property lookup resolves the original native
`Function.prototype.call`. A trace guards that native and its definition as well as
the target code; an own `call`, a changed prototype method, and a proxy remain observable.

An inlined JS callee binds a rest parameter to a `NEWLIST` of the inputs past its
positional parameters and `arguments` to the `js_arguments` helper's object of the explicit
inputs, both made before the call window is written (an exit there runs the call again).
While it has no own-property table, an `arguments` object's `length` and in-bounds items are
its list's, read under guards of its exact type and the table's absence. A trace inlines only
calls the interpreter enters as frames in the caller's dispatch: `target.apply`,
`Reflect.apply` and `JsReferenceApply` run their target in a nested call of the native, so a
trace calls the native (inlining their target left the loop frame at recording). A `*` pack
that is a list the trace made and nothing used since (`fresh_list_items`: no reads, writes,
passes or stores, no `CALLG` or Python-running helper after it) gives its stored values. A
spread (`ArraySpread`, Python's `LIST_EXTEND`) into such a fresh list of another fresh list or
tuple, or (JS) of an ordinary dense array of at most 16 items guarded to its header and
length and loaded, makes a new list of both, which every slot holding the target then
holds, so the rest array, the spread's argument list and the literal all sink when the
callee does not keep them.

A lexical private brand uses the weak identity table's inline key/value pair for
its first receiver. It is an ephemeron entry, not a strong cache: the table marks its
value only while the key lives, and sweep clears both words when the key dies. A trace
can read an int or a function from a lone inline entry by guarding the brand and
the live nonvacant key, then checking the current value's tag. It does not pin the
receiver or the captured value. A private name has one declaration kind across all
receivers. For methods the brand enforces read-only assignment and stores the function
directly, just as a field stores its value. Only accessors need per-receiver descriptors.

**Call shapes** (`calls.rs`). How each call becomes a frame or a call:

| Callee | Window, values | IR |
|---|---|---|
| `CALL` of an exact Python function | B, the C values | An exact-arity positional call to a closure guards its code and linked entry: captures, namespaces and exits use the live function. Other ordinary calls guard identity; omitted defaults are constants under `func.version`. |
| Positional call to a JS closure | B or B+1; receiver if supplied, missing parameters `undefined` and excess inputs dropped on the plain binder path | guard the exact function tag, live `func.code`, and linked entry. The live closure supplies the captures, globals and builtins. A function defined at the top level (code without `NESTED`, made once per evaluation of its module) is instead pinned by identity under a `func.version` dependency: its captures, globals and code become trace constants, and a cell holding it is loaded with one identity guard; another function object of the same code fails that guard. Exits restore that same closure into `FUNC_SLOT` using a code marker and a normal value entry; a side head can inherit the function from the parent's materialized slot without an exemplar-identity guard. |
| `CALL_METHOD` with a receiver (`LOAD_METHOD_FUNC`/`_POLY`) | B, the receiver and the C values | as above |
| `CALL_METHOD` with `NO_SELF` (`LOAD_METHOD_MODULE`, staticmethods) | B + 1, the C values | `NO_SELF` guard on R[B]; as above |
| `math.isfinite`/`isFinite` or `math.isnan`/`isNaN` | one positional immediate int or float | identity and definition-word guards, then the boolean inline ([jit-ir.md §6.3](jit-ir.md#63-typed-native-calls-helperstyped-recordcallstypedrs-adr-0184)); other arguments keep the language binding's conversions |
| `CALL`/`CALL_METHOD` of another native whose definition has a `NativeSig` (ADR 0184) | the positional window the boxed body gets (a descriptor's receiver or a JS prototype method's `this` first, no bound `self`), exactly the sig's count, each value of a kind the sig accepts | identity and definition-word guards, a descriptor's receiver type, per-argument kind and range guards and exact conversions, then one typed call whose op follows the sig's effects ([jit-ir.md §6.3](jit-ir.md#63-typed-native-calls-helperstyped-recordcallstypedrs-adr-0184)); `CALLBACKS` sigs only at inline depth 0, followed by `exc_pending` + `ERRCHK` |
| `CALL`/`CALL_METHOD` of a native declared a leaf (`MethodDef::as_leaf`, ADR 0223) without a typed entry for the call | receiver (a descriptor's first value, or a builtin's bound `self` as a constant), then at most 2 positional values of an arity the body takes (`descr::def_takes`), each of its declared kind (`LeafArg`, `as_leaf_when`); a leaf that may release the GIL (`YIELDS`) only at inline depth 0 with no unpublished cell | identity and definition-word guards, a descriptor's exact receiver type unless the definition takes any receiver, each argument's kind (tag, exact `bytes` type and length bound, int range); one call of the definition's leaf row (`trace_leaf` over the boxed body) whose op follows the declared effects, `ERRCHK` if it may raise; no decline guard ([jit-ir.md §6.4](jit-ir.md#64-leaf-calls-and-native-special-methods-adr-0223)) |
| `CALL_METHOD` of a native with a trace body | receiver if present, then the C values | `TRACE_NATIVE` with the site's constant keyword names or `None` |
| `CALL` of a `method` of an exact function (hoisted or fresh) | B (`CALL`) or B + 1 (`NO_SELF`); `__self__` first, the values shifted up one | `hdr.type == method`; `FLOAD method.func` == the function; `FLOAD method.self` bound first; `push_frame` |
| `CALL` of a class on its Python-`__init__` plan | B + 2, the instance then the values | class identity, `type.version`, metatype; guarded `NEWOBJ`; `push_init_frame` |
| a call of an exact function or a `method` of one whose signature needs the binder (`CALL`/`CALL_METHOD` with keyword-only parameters, `*args`, `**kwargs`; every keyword-bearing call) | B (B + 1 for `NO_SELF`), the binder's parameter slots (`__self__` first) | callee identity (a method: as above), `func.version`; positional defaults as constants, keyword-only defaults loaded from `__kwdefaults__` behind its keys version, `*args` a `NEWTUPLE`, `**kwargs` `new_dict` + `dict_set`; `push_frame` with every parameter slot |
| `CALL_EX` (`f(*a, **k)`) of an exact function or a `method` of one, `*` pack an exact tuple or list, `**` pack `None` or an exact dict of str keys | B, as above | as above; a tuple the trace built passes its values, another list or tuple its length guarded and items loaded; the dict's size guarded and each recorded key looked up (`dict_lookup`, guarded present); more than one key collected into `**kwargs` from a `**` pack is refused (its order is not guarded) |
| an instance whose type's `__call__` is an exact function | B: the instance then the values (shifted up one for `CALL`) | the instance's type version; `push_frame` |
| `super().m(...)` (`LOAD_SUPER_METHOD`) | as `LOAD_METHOD_FUNC` | `super` and the class by identity, the instance's type version; (function, instance) |
| Python `__getitem__`/`__setitem__` (`GET_ITEM`/`SET_ITEM` on an instance whose type slot holds an exact function) | above the current frame (`push_above_frame`) | the instance's type version; result to A / dropped |
| an operator whose first protocol step is a Python special method (`vm::dunder::operator_step`: binary, in-place, value-producing comparison) | the interpreter's `CONT_OPERATOR` frame above the current one | instance operands' type versions; `push_above_frame(.., AboveResult::Operator)`, whose `RETURN` guards a result other than `NotImplemented` |
| an operator whose first protocol step that can act is a native special method with a typed entry over two `Value`s or a leaf body (`vm::dunder::native_operator_step`; steps of exact `bool`/`int`/`float`/`complex` with a non-number other operand are passed over) | the step's receiver and argument, in its order | instance operands' type versions; the slot's definition word; the typed call or leaf call; a `Value` result guarded `NE NotImplemented` with a declined snapshot before the instruction (the interpreter then runs the whole protocol); in a `BR_CMP_*` branch (a body without writes, callbacks or GIL release only) the result also unboxed to `bool` under a declined snapshot, and the branch guards its truth ([jit-ir.md §6.4](jit-ir.md#64-leaf-calls-and-native-special-methods-adr-0223)) |
| `len(x)`, the truth of `x`, `x[k]` on a native type whose `__len__`/`__getitem__` has a typed entry over `Value`s or a leaf body | the receiver (its type guarded), then the key | the definition word; the typed call or leaf call (`__len__`'s result unboxed to `int` when boxed) |
| `ITER_NEXT_NATIVE` of an exact `map`/`filter` whose Python function the interpreter calls as a frame (`vm::dunder::iter_call`; narrow only) | the source's step (a leaf iterator inline, a dict/set iterator through `container_next`) and the function as the interpreter's `CONT_MAP`/`CONT_FILTER` frame | before the source moves: the iterator's exact type and no inline values, `map`'s one source, the function's identity and `FuncVersion`; `push_above_frame(.., AboveResult::IterCall)`; a filter's `RETURN` guards the truth of the result as recorded (`control::guard_result_truth`); exits inside the function list the loop's registers live at the `ITER_NEXT` and its A; links, `raise_through` and consumers refuse these frames (`InlineFrame::plain_return`) |
| leaf builtins (whitelist) | — | IR or a pure/raising helper behind an identity guard; `min(xs)`/`max(xs)` of an exact list or tuple of 1–8 ints or floats: its length guarded, each item loaded and unboxed, a `MIN`/`MAX` chain; longer ones, `sum(xs)` of ints and `sum(d.values())` of an exact dict's int values: the `seq_fold` helper (row 83, `MISSING` for another item kind or an int sum past the immediate range, guarded); `set.add(x)`, `set.remove(x)` and `set.discard(x)` on an exact set: guarded first-slot mutation or helper ([jit-ir.md §3.6](jit-ir.md#36-inline-fast-paths-gate-14-round-2)); `bisect.bisect_left(a, x)` / `bisect_right(a, x)` of a float or int in an exact list or tuple whose probed items are floats or immediate ints at recording: the load-only `bisect_scalar` helper (row 112: the sequence boxed, the item as a float in an FP register (an int converts exactly), the side as an `i64`; `objects::float::bisect`, comparing an immediate int item as the float it converts to), its `i64` result guarded `>= 0` (`-1`: another sequence or item kind, the interpreter decides) and narrowed to an int; as a `CALLL` it forwards nothing and kills nothing |
| builtin container constructors (`enumerate`, `zip`, `reversed`, `list`, `tuple` over 1–2 exact list/tuple/str/dict; `str`, `int`, `float` of one exact int/float/str) | — | callee identity and argument kinds guarded; `new_builtin` helper, `ERRCHK` |
| `isinstance(x, C)` / `isinstance(x, (C1, …))` with plain classes (metaclass `type`) | — | the class identity (or the tuple's length and items), x's kind or type version; the constant outcome, `True` or `False` |
| an exception class (metaclass `type`, native `__new__`/`__init__`; ≤ 2 arguments) | — | callee identity and class version guarded; `new_builtin` helper, `ERRCHK` (works in inlined frames) |
| any other builtin type | — | `CALLG` (its construction runs no Python frame of its own) |
| whitelisted methods of exact str/list/dict (`calls::NATIVE_METHODS`) | — | callee identity, receiver and argument kinds guarded; `native_method` helper, `ERRCHK` |
| other builtins | — | `CALLG` |
| anything else (a binding the binder would reject, another pack shape, callable instances with binder signatures, refused inlining) | — | the recording stops (`call into Python`): a trace never runs Python as a nested interpreter activation; stitching (§"Stitching") will end the trace at such a call instead |

Decisions at a call read the call window as the trace holds it (`calls::slot_value`: the
slot map's constant for a window slot, else the runtime value): a lowering may leave the window
in another, equivalent shape than the interpreter's (a classmethod's function and class where
the interpreter has a bound method and `NO_SELF`; a method found on the receiver's type, staged
as the function and the receiver, where the interpreter's `LOAD_METHOD` on a type with a Python
`__getattr__` staged the bound method and `NO_SELF`: `calls::window_receiver` then takes the
bound method's `__self__` as the receiver, never `NO_SELF`). Property and `getset` accessors
that may run Python: a property's getter or setter on the site's plan (type version guarded, an
exact function of arity 1 or 2) is inlined as a frame above the current one
(`Recorder::push_above_frame`, result to A or dropped); any other accessor stops the
recording (`call into Python`). A call whose signature needs the binder is bound at
recording (`calls::bind_plan`, CPython's `initialize_locals` rules, then
`calls::inline_bound`): no binder runs in the trace, and the guards (callee identity,
`func.version`, the `__kwdefaults__` keys version, the pack shapes) fix the binding exactly,
so a call the binder would reject fails a guard and raises in the interpreter; a binding that
raises at recording stops the recording. `LIST_EXTEND` of an exact list by an exact list or
tuple and `DICT_MERGE` of an exact dict of fresh str keys (the packs of `f(x, *a, **k)`) are
the `list_extend` and `dict_merge_str` helpers. Generic and over-polymorphic attribute sites take a plan resolved at recording
(`objects::attrs::probe_load`: inline values, `Instance` slot fields, class values and method
descriptors behind their shadow checks).

**Generator frames: guards and fields** (the call lowering's part; frames,
snapshots and the alias class are the recorder core's). The generator object
(`vm::generator::GenCore`, `#[repr(C)]`, slot image inline at byte 112) is addressed through
the field ids `gen.state` (u8 @16), `gen.pc` (u32 @24, the resume word offset), `gen.yield_pc`
(u32 @28), `gen.image_top` (u32 @40), `gen.func` (val @48, read-only) and `gen.image` (val @112,
the first image slot: `FREF gen.image`, then `AREF`/`ALOAD`/`ASTORE` with a `KI64` slot index,
exactly like `tuple.item0`). Inlining the body of a generator `g` from its resume point
(`access::gen_frame_guards(rec, g, code, pc)`):

1. `FLOAD g hdr.type == KPTR(generator type)` (exact `generator`, not a coroutine);
2. `FLOAD g gen.state == K32 state`, the state recorded: 1 (suspended at a `YIELD`) or 0
   (created and not started: the body starts at its pc, `ENTER` and `RESUME` recorded by
   the core). Generators nest: an `ITER_NEXT` or `SEND` in an inlined generator body inlines
   the inner generator too (`can_push_gen`), and `SEND` delegating to a generator
   (`iter::send`) inlines it the same way;
3. `FLOAD g gen.func`, `FLOAD func.code == KPTR(code)` (code identity: every evaluation of a
   generator expression makes a new function of the same code);
4. `FLOAD g gen.pc == K32(pc)` (the resume point the inlined body starts at).
5. `FLOAD g gen.frame == None` (full inline image, no materialized frame). A JS coroutine
   may reserve only its argument slots or the largest suspension prefix observed for its code.
   Its raw frame marker is `MISSING`, not `None`, even if a later suspension spills into a
   GC-managed buffer. An observed frame also fails the guard: `suspend` must clear its stale
   slots. The recorder applies the same test before reading an inline image.

The recorder then enters the generator frame: `ITER_NEXT` on an exact generator checks
`Recorder::can_push_gen`, emits these guards and calls `Recorder::push_gen_frame`; any other
generator step stops the recording (`call into Python`): resuming it would be a nested
interpreter activation.

Each slot of the inlined body is `access::gen_slot(rec, g, i)` (the `AREF` of image slot `i`).
At each `YIELD` the trace leaves the object exactly as the interpreter's `suspend` would
(`access::gen_suspend(rec, g, resume_pc, yield_pc, image_top)`): the image slots the `YIELD`
keeps live stored, `gen.pc`, `gen.yield_pc`, `gen.image_top` and `gen.state = 1` stored, then
`OBAR g`. Exhaustion (`RETURN` in the generator, the `StopIteration` path) leaves the loop
through a guard on the recorded outcome. The `YIELD`'s send slot B, when it is a temporary
(not a local, which `gi_frame.f_locals` shows) and not the item's register, is stored as
`None`: every resumption writes it before anything reads it and the `YIELD` is under no
handler, so the interpreter's value there is dead; a wide int (`i64`) there would otherwise
be boxed into a new big int at every `YIELD` (`seed = (a * seed + c) % m; yield seed`).
A generator resumed after another one of the same recording is guarded distinct from it
(`NE g other`, at most `RESUMED_MAX` = 4 remembered): the memory optimiser then keeps each
one's image slots and state across the other's suspension, so in a loop the slots a body
never writes are loaded once and the ones it writes are carried in registers.

**Speculated divisors** (`record/divisor.rs`). The divisor of an int `//` or `%` (Python's, and
JavaScript's `%` of two immediate ints) that is not a constant of the trace is speculated on
when it is an `int` the trace loaded (an `SLOAD`, `ALOAD`, `ILOAD`, `FLOAD` or `XLOAD` behind
its type guard or a conversion: a local, an attribute, a slot of a generator's image; never a
value the trace computed, such as an induction variable) and its value at recording is at
least 2 in magnitude: the recorder emits `EQ divisor, K` under its own snapshot, flagged
`SNAP_SPECULATED` (0x80), and divides by the constant. FOLD turns a power of two into
`BAND x, K-1` (`%`; the guard bit goes) or `PSAR x, log2 K` (`//`), and any other constant
into a multiplication by its reciprocal (`UMULH` and a shift, with the sign fix-up and, for
`%`, the multiply-subtract; `opt::fold::emit_divmod`), on `int` and on `i64`: all keep
Python's floor semantics (JavaScript's truncating `%` divides magnitudes behind its sign
guards). In a loop the guard is invariant and leaves the body. The hardware divider's latency
(about 7 to 10 cycles on arm64, 10 to 18 on x86-64) is what a loop-carried chain pays in full:
a linear congruential generator `seed = (seed * ia + ic) % im` whose modulus is a generator's
local ran at 23 cycles per step against 17.5 with the reciprocal on Apple M4. When exits
through the flagged snapshot turn hot the divisor varies: the engine remembers the
instruction's address (`record::refuse_divisor`, a per-thread hint table of at most 4096
sites; a stale address only costs that site the speculation), no later recording of that
instruction speculates, and a root loop trace is retired once for retraining (§10.5), so its
loop body divides instead of leaving through the guard and a side trace at every pass.
The engine logs the retraining as `speculated value varies`.

The JS absent-key proof on a literal template (`record/js.rs` `guard_shape_miss`: the key's
hash bit is clear in the template's 16-bit `frozen.key_filter`) guards that bit under the same
flagged snapshot and the same per-instruction refusal: keys that vary at the site collide with
the template's keys for some hash seeds (string hashes are randomized per process), and a hot
collision exit refuses the site and retrains the root, which then proves absence with the
dict probe (`DPROBE`) for every key instead of a side trace per colliding pass. A counter's
inline hit (§ "Counters" above) is refused the same way when its misses turn hot.

Floating JS Number `%` also uses this guard for a loaded immediate power-of-two divisor.
Its reduction scales the dividend's magnitude by the exact reciprocal, truncates, and
subtracts the rescaled quotient. Restoring the dividend's sign preserves `-0` on exact
negative multiples; other divisors retain the normal remainder path.

**JS int products** (`record/js.rs` `int_arithmetic`). `x * y` on two immediate ints whose
product stays immediate is a `MULOV` and a guard on the sign of a zero product: recorded
non-zero, `NE product, 0` (a zero product may be `-0`); recorded `+0`, `GE (BOR x, y), 0`
(no negative factor); recorded `-0`, the guards `LT negative, 0` and `EQ other, 0` and the
constant. `x * x` (one SSA value as both operands) gets no such guard: a square is `-0`
for no int.

**Inlined consumers** (`record/consume.rs`, ADR 0093). `all(…)`, `any(…)`, `sum(…)`, `min(…)` and
`max(…)` of a generator expression in the loop frame (`GET_ITER` of an exact list, tuple, str, dict or range, the
`CALL` of the expression's function, the builtin's `CALL`) record no generator object: the
`GET_ITER` is the mark; the generator's `CALL` is left unmade (its register holds nothing in
the slot map) when the next instruction is the consumer's `CALL` on it; there the expression's
body becomes an inlined frame whose slots are all in the slot map (the iterator its only
parameter), recorded instruction by instruction while the interpreter runs it in the
consumer's nested driver (`Recorder::enter_consumer`; `RecordSink::follows_nested` keeps that
one nested activation on the recording dispatch instead of suspending the recording). Each
`YIELD` is the consumer's step on
the item: `all`/`any` test a bool, `None` or int item (its kind guarded) and stop at the
deciding one with the constant result, `sum` adds int items (`ADDOV`) or float items, `min`/`max`
chain `MIN`/`MAX` over int items or float items (the first of equal items stays); the
body's `RETURN` gives `True`/`False`/the sum/the extreme (an empty one gives the call to `CALLG`). Until the call has its result every snapshot is
the state before the mark: an exit runs the whole expression again in the interpreter, which
is sound because the body only reads and its iterator is fresh (the trace's `NEWITER` is then
dead after the call and sinks). The body's back edges are unrolled (`LOOP_UNROLL`), so the
trace is specialised to the number of items seen; other lengths exit at the iterator's guard.
An unsupported operation in the body (e.g. a Python call or an item whose truth needs
Python) gives the call to `CALLG` with the generator made (`abandon_consumer`), except for
`str.join`'s same-driver path below.
The pattern is recognised in an inlined function's frame too (not in a generator body; the
mark records its inline depth and the mark's snapshot holds the frames, which an exit
rebuilds); there a body that cannot be recorded cannot become a `CALLG` step, so the consumer
frame is dropped, the IR and slot map go back to the mark and the recording ends as for any
unrecordable instruction of an inlined frame (a call link, or a stitch before the loop frame's
call, §15: `abandon_inner_consumer`), or, when the loop-frame instruction is no call (none, or
an `ITER_NEXT`), at the mark (`Recorder::close_inner`: a `Stop` tail whose last snapshot holds
the inlined frames, which its exit builds; `compile.rs` links a `Stop` tail only from a depth-0
snapshot). A `CALL` of the exact `enumerate`,
`zip` or `reversed` class over exact lists, tuples, strs or dicts right before the `GET_ITER` of
its result (`calls::fresh_iterator_call`) is the mark instead: an exit makes the iterator again.
`tuple(…)` and `list(…)` (the exact classes) and `separator.join(…)` (a `CALL_METHOD` of
`str.join` on an exact str, the generator in B + 1, the separator typed `str` at the call)
collect: each `YIELD` keeps the item (at most 32; `join`: an exact str, its kind guarded, at
most `JOIN_MAX`), and after the body's frame is left, still under the mark's snapshot
(`Recorder::collected`), the result is a `NEWTUPLE`/`NEWLIST` of the items (sunk unless it
escapes) or the join (`str_join_items` for one to three items, else `str_join` of their
tuple); a refused join exits to the mark like any other guard. `sorted(…)` and the exact
`set`, `frozenset` and `dict` classes collect too, only items that build without Python
(`sorted`: all numbers or all exact strs; `set`/`frozenset`: numbers, exact strs, `None`;
`dict`: exact pairs with such keys; anything else gives the call to `CALLG`), and build the
result with `consumer_build` (row 95) from the items' tuple, guarded `NE MISSING` under the
mark's snapshot.

**Join with a traced generator.** If the object-free `str.join` lowering cannot inline the
body, it materializes the generator and stitches at the method call instead of stepping it
with `CALLG`. With the tracing JIT enabled, an exact `str.join` method on an exact separator
and created or suspended generator pushes a fed `GEN` frame in the same driver
(`INFO_JOIN_RESUMER | INFO_FEED_RESUMER`). The frame's two saved words root the private
parts list and any parked error from a traced offer. Its loop and continuation traces offer
items to the list via `feed`; Python calls run from an actual generator frame and can link
to their entry and return traces without replaying prior yields or side effects. After
exhaustion the VM validates and joins the accumulated parts, then runs the continuation
after the call. An exception in the generator unwinds at the call, and a sink error leaves
the generator suspended at the failed offer. Active tracing, monitoring or allocation
observation, a running or finished generator, and other join forms keep the ordinary native
path.

**Native consumers over a generator argument** (`sum`, `any`, `all`, `''.join`, `list`,
`tuple`, `min`, `max`, set and dict construction: `objects::container::GeneratorSink`). In
the ordinary native path (`vm::generator::consume`, `INFO_FEED_RESUMER`) each `YIELD` offers
its item to the sink and continues at the resume point. The generator's own loop is then an
ordinary root loop trace: `iter::guard_fed` is its
entry guard (the loop frame's raw `FrameInfo` word, `XLOAD [BASE - 8]`, has the feed flag),
and each `YIELD` is `iter::feed_yield`: an active integer or float sum can accept a matching
item directly (jit-ir.md §5.8). Other offers use `feed` (row 36; `True` when the sink took
the item). A declined offer, including integer overflow before the sum is written, exits on
the `YIELD`'s own snapshot. A sink error surfaces when the interpreter re-executes the
`YIELD`; a successful offer leaves `None` in the send slot B. Except for the join path above,
a recording that reaches the consumer's call site at depth 0 records it as `CALLG` (as any
builtin called with a generator, Python function or bound method among its arguments): the
compiled step runs the consumer natively, and its generator's fed
loop trace is entered from `consume`. While recording, the step runs the generator as nested
frames under the recording dispatch, where no trace is entered; past `record::NESTED_MAX`
nested instructions the recording ends (`nested run too long`) and the nested run goes on at
full speed, so a consumer over a large input (raytrace's final `sum` over every pixel) costs
the recording a bounded amount. Inside an inlined frame the call ends the recording there
(a call link into the frame's entry trace, or a stitch).

**Entry traces: arguments.** A function-entry trace starts at `ENTER` with the frame's
parameters bound in slots `0..nargs`. They are guarded lazily: the first typed read of a
parameter (`Recorder::get`) emits its `SLOAD` with the type check of the kind seen at
recording (the entry snapshot, pc of `ENTER`), and a value only moved stays an unguarded `val`
`SLOAD`. A call with another argument shape fails that guard at entry, declines to the
interpreter, and the exit may grow a side trace for the other shape. Defaults the interpreter
filled are ordinary parameter slots by then. Values the function reads from its own
function object (globals and builtins through `func.globals`/`func.builtins`, free variables
through `func.closure`) come from the frame's function word (`XLOAD [BASE - 16]` at depth 0),
so one entry trace serves every closure of the same code.

A closed trace is handed to the registered `record::Backend` (`TraceRecorder::set_backend`),
verified first (`ir::verify::verify`, a failure gives the start up as `invalid IR: …`) in debug
builds and under `X2_JIT_VERIFY`, which the corpus runner and jitfuzz set. With `--jit-dump=ir`, stdout shows `[jit] ir` and the
IR under the installed trace ID, matching native listings and summaries even after a
failed recording. A backend rejection prints `[jit] uninstalled ir` and the recording's
IR. Without a backend the recorder dumps and keeps the IR (`TraceRecorder::take_finished`)
and gives up the start with `no backend`.
`record::Finished` carries the IR, the `TraceStart`, the roots, the loop frame's slots at
the start and at the close, the plain trace (`plain`) and the loop optimisation's failure
(`loop_error`, `None` when `ir` loops). Tests replay the plain trace on the start slots with
`ir::interp::run` and compare its exit with the close slots, then check that the looping
trace leaves the loop where iterating the plain trace does.

## 12. The loop optimiser (`jit::opt::loop_`, ADR 0062)

`loop_::optimize(buf, opt)` ports LuaJIT `lj_opt_loop.c`. It runs on the trace the recorder
closed: snapshot 0 covers the first instruction, and the last snapshot (the loop snapshot)
follows the last instruction.

- **Copy-substitution.** It appends `LOOP` (guarded `nil`); the recorded instructions become
  the pre-roll. Every recorded instruction is emitted again through `opt::Opt` with its
  operands substituted, which makes the loop body. Guard, pure and address instructions whose
  operands did not change are loop-invariant: the pre-roll's copy serves, so invariant guards
  are hoisted. Loads CSE against the pre-roll under FOLD's floors.
  Synthetic wide counter initializers have no body copy and are kept out of body CSE:
  only the counter's own header slot can seed one, and neither its value nor its conversion
  may be carried by a `PHI` (jit-ir.md §11.5).
- **Snapshots in the body.** Each recorded snapshot (from 1, or from 0 when the recorder moved
  it off the header) is copied before its first instruction. The copy has substituted refs,
  merged with the loop snapshot's entries for the slots it does not list. The merge is skipped
  after the pre-roll's first `CALLG`, because the body's `CALLG` has written the frame back by
  then. `SNAP_SYNC` snapshots are copied empty. The body ends with the loop snapshot's substituted copy and
  `POLL`: the poll belongs to the body, and the pre-roll has none.
- **`SLOAD` forwarding.** A body `SLOAD` takes the slot's loop-snapshot value: the same type,
  `BOX` of a typed value for a `val` load, or a guarded `UNBOX` of a `val` for a typed load.
  A slot the loop snapshot does not list keeps the pre-roll's load. There are two exceptions,
  both of which load again: an `SLOAD` after a body `CALLG`, and an unlisted slot when the
  pre-roll has a `CALLG`.
- **PHIs.** Loop-carried candidates are collected while copying and through the loop
  snapshot's slots. LuaJIT's five passes then use `IrType::PHI`/`MARK` to drop invariants and
  values whose body copy no instruction or snapshot uses. Each remaining candidate gets one
  `PHI lref rref` below the `POLL`; both operands carry the `PHI` flag (pre-roll `lref`, and
  body `rref` when it is above `LOOP`). There are at most `MAX_PHI` = 64.
- **The cap on carried values** (`loop_::Carried`, `optimize_within`). The assembler gives a
  `PHI` a register while two of its class are free and shuffles no spill slots (`asm::phi`,
  LuaJIT `NYIPHI`), so a loop keeps at most one value less than the backend's allocatable
  registers of a class in `PHI`s (`Carried::HOST`: 11 general and 14 float on x86-64, 23 and
  31 on arm64). When the `PHI`s left after the five passes exceed that, the forwarded loads
  that made the most of them are found: each `PHI` is traced through its defining
  instruction's operands to the body load whose forwarding to the previous iteration's
  store made its candidate (a carried object costs its boxed value, its unboxed view, the
  addresses into it and the fields loaded through it). The loop is undone and copied again
  with those loads emitted as loads (unforwarded, reading what the previous iteration
  stored), at most `CAP_ROUNDS` = 3 times. Carried values no load made (slots, arithmetic)
  cannot be given up this way and stay. Float values are exempt when none is carried into
  another (no `PHI`'s right operand is a `PHI`'s left one, and no operand is shared by two
  `PHI`s): those beyond the registers each live in a spill slot of their own (`asm::phi`
  shares it between the two operands, or copies it once per iteration), which needs no
  shuffling and costs less than a load with its type guard (n-body's thirty velocity and
  position components).
- **A loop the assembler gives up** (`jit::compile`, `AsmError::PhiTooComplex` on a `Link::Loop`
  trace) is installed as the recorded iteration without `LOOP` (`Finished::plain`, ending at
  the header with `Link::Stop`), its tail eligible for fast-exit promotion even though it resumes at
  the root's anchor (it ran the whole trace: that is progress). On promotion its block enters the
  trace again (`Engine::link_own_tail`, the event `link tail N of trace T to its own start`):
  every pass writes the frame back and runs the trace's slot loads and guards once more.
  Without this the loop anchor was penalised into a blacklist and the loop ran in the
  interpreter and in whatever traces its calls grew.
- **Failures** (`LoopError`): `TypeInstability` (a loop-carried value's type differs from
  the recorded one, e.g. an int slot that ends a float, a flipping bool), `GuardFails`,
  `TooManyPhis`, `Frames`, `NotALoop`, `Full`. Every failure is undone (`loop_undo`): IR and
  snapshots return to the recorded iteration and the flags are cleared. The recorder then
  keeps the plain trace, except that a root loop recording with `TypeInstability` records up
  to `record::unstable::INSTUNROLL` = 4 more iterations through its header first, closing
  as soon as the types at the header match the entry (ADR 0090). `Full` aborts the recording
  with `trace too long`.

## 13. The x86-64 backend (`jit::asm::x64`) and trace installation (`jit::compile`)

The x86-64 port of LuaJIT `lj_asm_x86.h` over the assembler core (`asm/{mod,ra,snap,phi}.rs`,
jit-ir.md §7.6) and the encoder `emit::x64`; same entry points as the arm64 backend:
`assemble_into(ir, buffer, origin, trace_id, input) -> (Assembled, exit_stubs)` (code ends at
the buffer's end; `Assembled.start` is the entry) and `patch_exit(origin, stubs, exitno,
target)` (rewrites exit stub `exitno` into `jmp rel32 target`, which every guard of that exit
reaches).

- **Registers**: BASE `rbx`, TH `r12`, scratch `r11`/`xmm15`; values in `rax rcx rdx rsi rdi
  r8 r9 r10 r13 r14 r15`, `xmm0`-`xmm14`; spill slot `s` is `[rsp + 8s]`.
- **Two-operand forms**: every register is allocated before the instruction is emitted, the
  left operand is moved into the destination last (it executes first). Code that consumes
  `r11` or the flags is never separated from its producer by an allocation.
- **Fusion**: unguarded loads of a whole word (`val`, raw 64-bit fields, unchecked floats)
  whose only remaining use is the instruction being assembled become memory operands, as do
  spill slots and `FREF`/`IREF`/`AREF` addresses (`[base + index*8 + disp]`, an `AREF` of an
  `FREF` in one operand), when no store, call or `CALLG` lies in between; constants that fit
  a sign-extended 32-bit immediate become immediates. An address with a constant offset
  (`FREF`, `IREF`, an `AREF` by a constant, `ADD ptr, k`) fuses even when it is loop
  invariant, as on arm64: the object's register replaces one address register per field.
  An indexed `AREF` fuses only within the loop (it needs two registers).
- **Exits**: stub `k` = `push imm32 k; jmp rel32 common`; `common: push imm32 trace_id; jmp
  handler` (or `jmp [rip]` with a literal). Guards are `jcc rel32`; the loop body's last guard
  is inverted into the back branch. Exit number `nsnap` is the *step exit* (§10.5).
  A linked tail (`tail_link`) writes the last snapshot back and ends in `jmp rel32 target`
  (`mov r11, target; jmp r11` out of range).
- **Ints**: `ADDOV`/`SUBOV`/`MULOV` (`x * (y >> 17)`) exit on `jo`; `FLOORDIV`/`MOD` divide the
  shifted values with `idiv` (quotient = payload, remainder shifted; no trap since divisors
  are multiples of 2^17), fix the sign towards the divisor and range-check the quotient with
  `imul r, r, 1 << 17; jo`. Variable raw shifts use BMI2 `shlx`/`shrx`/`sarx` with the count
  in any GPR when available, otherwise `cl`. Python shifts retain their negative-count and
  overflow checks; a hardware-masked count is not Python semantics.
  Boxing needs no 64-bit constant: `or r, tag17; ror r, 17` (heap and bool values are shifted
  up by 17 first); tag checks compare `bits >> 47`.
- **Floats**: `ucomisd` with operands swapped so the "above" conditions (false on unordered)
  decide; `EQ`/`NE` also test parity; `MIN`/`MAX` are `minsd`/`maxsd b, a`, which is Python's
  `b < a ? b : a` exactly; `floor`/`ceil`/`trunc` use SSE4.1 `roundsd` (without it a trace
  using them aborts); `MULERR` uses `vfmsub231sd` (FMA3: the recorder asks
  `target::fused_multiply()` before it emits the op). The paired operations (`FSQRT2`, `FDIV2`,
  `FHI`) need only SSE2: `unpcklpd` packs the inputs, `sqrtpd`/`divpd` computes both lanes, and
  `pshufd` extracts the high double. `CONV flt→int` truncates, converts back and compares
  (unordered exits).
- **Allocation**: an inline size-class pop tests the free bitmap before clearing its lowest
  set bit (`blsr` with BMI1, `lea; and` otherwise). An empty bitmap takes the helper path.
- **Not yet**: loop-start alignment (needs a second assembly pass).

`jit::compile::Compiler` is the `record::Backend` the engine registers with its recorder
(`jit::install`): for each finished recording it assembles the IR for the host instruction set
straight into the engine's reservation (`Engine::install_trace`), with the helper table
`helpers::table()` and `code_addr` = word 0 of the anchor's code; an assembler error becomes the
abort reason, `McodeFull` the engine's flush-and-retry abort. Tests: `crates/jit/tests/asm_x64.rs`
(x86-64 hosts, or `--target x86_64-apple-darwin` under Rosetta 2).

## 14. Function-entry root traces (LuaJIT hotcall, `rec_func_setup`, link types)

A hot function (its entry counter, `--hot-func`) starts a root recording at its entry; the
trace is anchored by `JENTER` over word 0 (`ENTER`).

**Anchor and `ENTER`.** The trace starts after `ENTER`: when the `JENTER` anchor is entered,
the engine performs `ENTER`'s work itself (`Engine::enter` for an entry anchor): the stack
check (`base + framesize + 4 <= stack_end`, else the anchor runs the saved `ENTER`, which
raises `RecursionError`), the high-water mark, and the non-parameter locals set to `UNBOUND`
(`clear_start..nlocals`); then it enters the trace. The recording starts at word 1 with that
state; no snapshot of an entry trace has pc 0 (re-running `ENTER` would clear restored locals).
Code that has not run has the lazy byte (ADR 0037) at word 0 and is never patched; resumable
code (generators, coroutines) and code without `OPTIMIZED` get no entry traces.

**Entry guards.** The recorder's first instructions guard the argument types it sees (typed
`SLOAD`s, snapshot at pc 1). A failure exits to the interpreter at pc 1; a hot entry guard
exit grows a side trace for the other shape, as loop exits do.

**Ends and links** (`record::Finished::link`, the backend's tail; jit-ir.md §7.6):

| Kind | When | Tail |
|---|---|---|
| `Return` (LuaJIT `LJ_TRLINK_RETURN`) | `RETURN` of the root frame | final snapshot at the `RETURN`; tail exit: the interpreter returns (a fast exit block) |
| `Trace(id)` (`LJ_TRLINK_ROOT`) | the recording reaches a loop header (depth 0) | the loop's trace exists: write back, jump to its entry (`Input::link`); else tail exit at the header (the loop gets its own root trace later) |
| `UpRec` (`LJ_TRLINK_UPREC`) | a self-recursive call reaches the recorded function's entry at depth `UPREC_DEPTH` (5; LuaJIT's `recunroll` is 2) | write back the final snapshot *with its frames* (headers as `exit::restore` writes them), `th.depth += frames`, high-water, then `BASE := innermost frame's BASE`, `ENTER`'s work for that frame (stack check and recursion limit as guards on the final snapshot), jump to the trace's own entry |
| `TailRec` (`LJ_TRLINK_TAILREC`) | a self tail call (frame replaced) | as `UpRec` without a new frame |
| `DownRec` (`LJ_TRLINK_DOWNREC`) | a root-frame `RETURN` into a traced continuation | pop the frame, write the caller's snapshot and jump to its trace (§14.1) |
| `DownExit` | a root-frame `RETURN` into `YIELD`, `SEND` or `WIDE` | pop the frame and exit at the caller's instruction (§14.1) |

The backend tails (`tail_link` for `Trace`, a new `tail_uprec(snapno, target)` for
`UpRec`/`TailRec`) cover the core, arm64 and x64. Exits taken after an up-recursion
link restore relative to the current BASE: the outer recursion levels are already in memory.

**Recorder.** `record::Finished::link` (`record::Link`) says how a trace ends:
- `Loop`: `LOOP`.
- `Stop`: a final snapshot without frames at a root-frame instruction (a side trace's anchor
  or start, an entry trace's loop header, a plain loop trace). The tail links to the trace
  anchored there, else exits.
- `Return`: a final snapshot at the root frame's `RETURN`.
- `UpRec`: a final snapshot at word 1 of the trace's own function in a new innermost frame,
  with every frame marker. The new frame's parameters and its locals as `UNBOUND` are listed.

An entry recording skips word 0, both the root frame's and every inlined callee's `ENTER` or
`JENTER` (the latter's locals become `UNBOUND` in the slot map). Its snapshot 0 is at word 1.
A self call that would make a sixth active frame of the function closes it with `UpRec`
(`MAX_RECURSION` = `UPREC_DEPTH` = 5; LuaJIT's `recunroll` is 2; ADR 0162). Below that depth a
self call is inlined in every kind of trace, so a side or continuation trace of a tree
recursion covers its four bottom levels without frames; at that depth it links into the
function's entry trace (`Link::Call`, §14.1). Deeper recursion of other functions falls back to an
opaque call.

**Engine.** Entry trips start recordings (`TraceStart { kind: Entry, anchor: 0, pc: word 0 }`);
the anchor, penalties, blacklisting, retirement and the short-run rule apply as for loops
(a retired or blacklisted entry anchor parks the entry counter at `u16::MAX`). The opaque call
of a non-inlined callee enters the callee's `JENTER` trace through the interpreter's normal call
path (trace-to-trace calls: §14.1). `jit::compile` maps the recording's
`Finished::link`: `Stop` sets `Input::link` to the entry of the trace anchored at the last
snapshot's pc (if any), `UpRec` of a root trace sets `Input::uprec` from `max_top`/`max_frames`
(a side trace leaves through the snapshot), `Return`/`Loop` need nothing.
`engine::ENTRY_TRACES` switches recording starts at function entries as a whole.

### 14.1 Trace-to-trace calls and returns (cross-trace UpRec and DownRec)

These keep calls and returns between traced functions in machine code, with real frames in
memory. They span the recorder links, the core and arm64 tails, and the engine, `compile.rs`
and the x64 tails.

`X2_JIT_NORECLINK` turns all three off: the recorder emits neither link, and the engine arms no
return continuations.

**1. Call links** (`record::Link::Call(id)`, generalised `UpRec`).
- **When.** A call the recorder does not inline, whose callee has a live entry trace `id`
  (`engine.trace_at(callee_code, 0)`), ends the recording. Inlining stays the first choice;
  this link is preferred over stitching when the entry trace exists.
- **Callee not recordable.** An inlined call of the loop frame (the outermost inlined frame,
  not a generator body) whose callee later fails to record (an instruction that would stitch
  or abort inside it) ends with the same link when the callee's function has an entry trace:
  the recorder saved the IR position and slot map at the callee's `ENTER`
  (`Recorder::push_point`), rolls back to them, drops the deeper inlined frames and closes as
  above. Guards before the frame (callee identity, method lookup) stay, so a polymorphic
  call site links one receiver's method here and grows a side trace per other receiver at
  that guard, each linking into its own method's entry trace. Not inside an elided
  exception's handler window (the callee could observe the exception).
- **Callee's compiled loop.** Reaching a live loop anchor inside ordinary inlined frames can
  end the trace at that header instead of rewinding the call. Short loops selected for
  unrolling, nest recordings, generator/consumer frames and overridden snapshots do not
  take this link. The caller keeps its guards and the callee prefix runs exactly once.
- **Snapshot.** At entry, as for `UpRec`: word 1, every frame marker including the callee's,
  and its non-parameter locals `UNBOUND`. At a loop header, the final snapshot holds the
  live state there, including locals the callee prefix wrote. This link polls before any
  frame is committed: the target could exit before reaching its own loop poll. A pending
  poll restores the snapshot and, if still eligible, resumes the target with the restored
  innermost BASE. The target's ordinary guards and snapshots do not change.
- **Mapping.** `compile.rs` sets `Input::uprec = UpRecLink { extent, frames, target }`:
  - `target` is the callee trace's entry (`None` = own start, today's self-recursion);
  - `extent`/`frames` are the *target's* room (`Trace::room`, `max_frames`).
- **Tail** (as `tail_uprec`): room and recursion-limit guards from the new BASE, which exit
  through the final snapshot so the interpreter makes the call and raises the overflow in
  the callee's language. Then values and header words exactly as `exit::restore` writes them, `th.depth += d`,
  the high-water mark (over the snapshot's top and every linked frame's whole top,
  `trace::frames_top`: the callee trace writes any slot of its frame without raising it),
  `BASE :=` the innermost frame, and a jump to `target`.
- **Callee side.** The callee trace runs with its frame in memory. Its exits resume in the
  interpreter in that frame, which later returns into the caller frame normally.

**2. Return continuations.** When a trace's `Return` tail (`Trace::returns`) is hot, the
engine reads the returning frame's header at the exit and arms a stitch point (§15) at the
caller's resume pc (`RET_SLOT`). This needs a `Py` frame kind, and the caller's function from
`CALLER_BASE`/`FUNC_SLOT`. So the code after a call is traced like any continuation.

**3. Return links** (`record::Link::DownRec` and `DownExit`).
- **When.** The recording reaches `RETURN` at depth 0. The caller (read at record time) must
  run optimized Python code at resume pc `R` of code `C`. Cells in that caller already exist
  and are neither rebuilt nor overwritten by the return. If there is a live trace at
  `engine.trace_at(C, R)` (or the return links to the trace being recorded), use
  `DownRec`. Otherwise use `DownExit` only at a canonical `YIELD`, `SEND` or `WIDE` word:
  those words cannot carry an anchor.
- **Guards** (recorder):
  - the returning frame's `RET_SLOT` word equals the recorded one (pc and kind);
  - (no guard on the caller's function: the return word's pc lies in its code, and a
    generator expression is a new closure at each evaluation);
  - `CALLER_BASE == BASE - 8k`, where `k` is the call window;
  - for a `Py` frame returning by `DownExit` or to a caller with cells, no frame object:
    otherwise the interpreter performs the return and hands off the frame's locals.
- **Snapshot.** The final snapshot's pc and slots are relative to the caller's code and
  base, and include the result in `ret_dst`. The engine roots the caller's code even when
  no trace starts there and while the returning trace is in a running retired generation.
- **Tail.** Both forms first set `BASE -= 8k` and `th.depth -= 1`. A `DownRec` then checks
  room for the target trace from the caller's base, writes the snapshot and jumps to the
  target. A failed room check or wide-value store exits in the caller. A `DownExit` has no
  target trace or additional room check: it jumps directly to the final snapshot's stub.
  The exit writes back the result, raises the high-water mark, and resumes at the caller's
  instruction without re-executing the return.
- **Generator frames.** A `GEN` frame resumed by a Python `SEND` (info flags 0, not fed)
  returns into the `SEND`'s jump target (decoded from the X word before the return word's pc);
  the recorder also guards the info word and `gen.frame == None` and calls `gen_retire` before
  the tail (§11 "Generator recursion").
- **Generator callers.** The caller may be a running generator's frame (resumable code): it
  is on the value stack like any frame, its `FUNC_SLOT` holds the function, and its trace at the
  resume pc is entered as at its anchor (a fed trace guards its feed there).
- **Waiting for the target.** A continuation (stitch) at a `RETURN`, or the caller-guard exit
  of a trace that is a bare return link, can only become a return link. While an anchorable
  caller's continuation has no trace, the engine arms it and the anchor waits disarmed (the
  callee's `Return` tail arms it again) or the exit waits `RETURN_REARM` more exits, instead of
  recording an abort (`no return target yet`) that would blacklist it. An anchorless resume
  point does not wait. A blacklisted JS continuation likewise permits a guarded
  `DownExit` into its caller. A native callback's entry frame returns to its native driver: it
  has no bytecode continuation to compile. A hot exit at that return waits instead of
  recording a bare return; future bytecode callers can still specialize the exit.
  A hot caller-guard failure at the returning trace's own anchor can
  record a side trace through the saved `RETURN` to specialize on a different caller.
- **Exclusions.** Return links do not pop a native-resumed generator or a general `Cont`
  frame. A class call's `CONT_INIT` can use `DownRec` into a traced continuation without
  cells. Other class returns go through the interpreter, which consults the frame-object
  registry for `Cont` frames.

**Room.** A trace's entry check covers the value-stack room and frames of what it reaches
without another check. Each trace has a *floor* (`Trace::floor`), what every way into it
guarantees: a root's room when it was installed (its own snapshots, recorded frames and the
trace its tail jumps into); a side trace's parent floor joined with its own need. Later
widening (a root widens for each side trace, `widen_extent`) helps only later entries: an
activation already running, and every link that baked the root's room earlier (a `Stop`
tail, a call, return or generator-call link: `Trace::link_in`), checked less. So a side trace
that needs more than its parent's floor checks its need in its own head before anything else
(`Input::room_check`; x64/arm64 `head_room`, LuaJIT `asm_head_side`'s stack check); a failure
takes the parent exit through the unsink handler (`exit::HEAD_ROOM` in the exit number). Such
a head also checks the room of the side trace's call link for another pass (same BASE and
depth: the new frame's base plus the callee's room, the frames pushed plus the callee's), and
the link then checks nothing (`UpRecLink::check`). A return link checks the caller trace's
room only beyond what every way into the returning trace guarantees (a root's own extent, a
side trace's parent floor and head check). A step-B generator side trace (entered from a fast
block's tail or a redirected entry after the full restore) has no head: it makes the same
check at its start, and a failure leaves through its own exit 0 (`ParentExit { trace: itself,
exit: 0 }` with `exit::HEAD_ROOM`; snapshot 0 is its start and the state is in memory). A
loop-tail link (`link_fast_tail`) is made only when the linking root covers the loop trace's
room (`Trace::covers`: widened while no link
into the root relies on its room, else within its floor). A redirected side-trace entry
checks the side trace's floor. Test `entry.rs` `side_traces_of_linked_targets_check_their_room`
(a 64 KiB value stack filled by recursion).

**Correctness rules.**
- Every in-mcode frame push has the room and recursion-limit guards, and exits to the
  interpreter, which raises.
- Header words are exactly the interpreter's, so exits, the collector, tracebacks and
  `sys._getframe` see real frames.
- `th.depth` and the high-water mark are kept current.
- Helpers that raise do so from published `th.pc`/`th.base` (`Raise` exits restore the frames
  first).
- Tracing turning on inhibits entries; a running trace finishes its path.
- A linked target that is retired keeps its code until the next flush, so links into it stay
  valid; its entry may become a jump to its anchor's new root or to its exit 0 (§10.5
  "Retired roots"). A flush drops every trace at once.

**Tests:**
- fib;
- mutual recursion a↔b;
- recursion to the limit, where the `RecursionError` and traceback depth match the
  interpreter;
- deep non-tail recursion returning through many traces;
- a callee whose entry trace is retired or flushed while callers link to it;
- a retired entry trace whose callers' links move to its re-recording, and a retired loop
  trace whose stitch trace's link moves to the loop's next root or is cut (`entry.rs`
  `links_into_a_retired_root_move_to_its_successor`,
  `links_into_a_retired_loop_root_are_moved_or_cut`);
- `--jit-stress`.

### 14.2 Nested loops (LuaJIT `LJ_TRLINK_ROOT`)

An outer loop's root recording that reaches, in its own frame, the header of an inner loop
that already has a trace no longer aborts (`inner loop`): it closes there with `Link::Stop`.
The outer trace writes its last snapshot back (the state at the inner header) and jumps
into the inner trace's entry, which loads what it needs from the frame (`compile.rs`
resolves the link through `Engine::trace_at`; the inner trace's room covers both). Nothing
else is recorded at the inner header: no call, no guard of the inner trace's state beyond
the inner trace's own entry guards. An inner header without a trace keeps the abort (the
inner loop gets its own root first).

The outer iteration's rest needs no new mechanism. The inner trace's loop-exit guard (the
exhausted `ITER_NEXT`, the failed loop condition) is the loop's normal exit: it fires once
per outer iteration, becomes hot and grows a side trace (§10.5). That side trace records
the outer body after the inner loop and closes where it meets the next anchor: the next
inner loop's header (another `Link::Stop`) or the outer header, now an anchor holding the
outer trace. The whole nest then runs in machine code: outer trace → inner trace → its
loop-exit side trace → outer trace. Every other inner exit is a side exit as before.

Invalidation: none new. A retired trace's code stays valid until a flush (only its anchor
is unpatched), so links into a retired inner trace keep running correct code; a flush drops
all traces and links at once. A root trace whose tail links into another trace is judged by
the work rule (`LONG_RUN_NANOS`), like stitch and entry traces that link. Both backends use
the existing link code (`Link::Stop`), so no backend work.

## 15. Stitching (LuaJIT `LJ_TRLINK_STITCH`, `rec_stitch`)

A call the recorder does not inline (a Python callee it cannot inline, or a native function
that calls back into Python) no longer runs as a nested activation from the trace. The trace
*ends* before it, the interpreter makes the call in-driver at its normal cost, and the
instruction after the call becomes a *stitch anchor*. There a continuation trace starts.
It spans the engine, anchors, dispatch and x64; the recorder's ends and continuation
recordings; the inline-or-stitch choice at each call site, which removes hot-path
`call_python`; and arm64 (tail exits only).

**Trace end** (`record::Link::Stitch(cont)`):
- A call-like instruction at depth 0 (`CALL*`, or `LOAD_ATTR`/`STORE_ATTR`/operators that run
  Python) ends the recording. Its final snapshot is the state before the call, at the call's
  pc; `cont` is the word after the call in the same frame.
- The tail is a plain tail exit (a fast exit block). `compile.rs` records it as
  `Trace::tail` and `cont` as `Trace::stitch`.
- A call inside an inlined frame that cannot be inlined rolls the recording back to the
  outermost call and stitches there. The outermost call may be a `WITH_ENTER` or `WITH_EXIT`
  whose Python `__enter__` or `__exit__` the trace inlines (jit-ir.md). The nested-activation
  helper remains only where no outermost stitch is possible, and never twice per iteration.

**Arming.** When the stitch trace's tail exit has been taken `hotexit` times, the engine
patches `JSTITCH` (`JLOOP + 2`, `AnchorKind::Stitch`) over `cont` (`Engine::arm_stitch`). The
anchor has no trace yet: its `AnchorEntry` is *armed* and carries an arrival countdown
(`hotexit`, at least `JS_STITCH_WARMUP` = 256 for JavaScript code outside JIT stress).
This also applies when a return tail arms a different caller's continuation: it is the
continuation, not the returning callee, which needs to be hot enough to compile.
`patch_anchor` accepts any instruction start for `Stitch`, except `WIDE`, `YIELD`, `SEND`
and the lazy entry. The engine arms nothing at a loop header, nor at the latch of a loop
without a trace (an instruction branching back to a header, e.g. the `ITER_NEXT` after a call
that ends the body): an anchor there stops that back edge's hot counter, so the loop itself
would never be recorded. An entry or stitch trace whose tail stops at the header of a loop without
a trace grows a side trace from that tail once it is hot (`Engine::exit`): the side recording
runs the untraced loop through to the next stop, so calls that link into the trace (retired
or not) no longer leave it at the header every time. When that loop already has a trace (it got one after the
tail was recorded), the hot tail's fast exit block is patched to jump straight into it
(`link_fast_tail`, as for generator side traces); until then the tail re-arms every
`RETURN_REARM` (1024) exits. The jump skips the loop trace's entry checks, so the linking
root must cover the loop trace's room and frames (`Trace::covers`, §14 "Room"): widened while
no link into it relies on its room, else the link is made only within its floor (test
`entry.rs` `tail_links_into_loop_traces_check_the_loops_room`, near the value stack's end).

A trace that ended before a call (`Link::Stitch`) was recorded when the callee could not be
followed. Once the function that `CALL` runs (the callee, a bound method's function, or the
target of a JS reference call; not the trace's own function, whose recursion has its links)
has an entry trace, a recording made now would follow the
callee or call-link into that trace, so the hot tail grows a side trace at the call
(`Engine::calls_traced_entry`, read from the restored frame; fixture
`jit_call_tail_side_trace.js`). A loop entered through its continuation trace is never retired
as too short, and without this its call went to the interpreter at every pass.

**Anchor.** `JSTITCH` uses the anchor handlers of `JLOOP` in every table (entering, stress,
saved, recording). `Engine::enter` at an armed anchor counts down. At zero it starts a root
recording, `TraceStart { kind: Stitch, anchor: cont, pc, latch: null, base, parent: None }`,
and returns `jit_api::RESTART`. The anchor then dispatches its own word through the thread's
*current* table, which is the recording table, so the recorder sees the start. An abort
penalises the anchor like a loop anchor; a blacklist unpatches it.

**Continuation recordings**:
- start at `cont` in the frame at depth 0, with the call's result in its register; the first
  instruction recorded is the anchor's saved instruction;
- guard slot types where they are first read (snapshot 0 at `cont`);
- end at a loop header (`Stop`, linking to its trace), at the next stitch point (`Stitch`), or
  at the root frame's `RETURN` (`Return`).

A recording that meets an armed anchor (no trace) records through its saved instruction. So
does a recording that meets a stitch anchor with a trace inside an inlined frame: the
continuation of a call is no loop, no trace links into another one from an inlined frame,
and ending there would give up (`inner loop`) every recording that inlines the function
once one of its continuations has a trace. A
continuation whose first instruction is itself a call that stitches is given up at once: the
recorder calls `Engine::move_stitch(code, cont, next)`, which blacklists `cont` and arms the
word after that call instead, so chains of calls still get continuations. No side trace starts
at an exit that resumes at a `RETURN`/`RETURN_NONE` (it would record nothing); with call/return links on it records the return link instead). No side trace starts in
generator code (resumable) unless its frame is fed by a native consumer (`INFO_FEED_RESUMER`): its paths end at the next `YIELD`/`SEND`, so side traces there
are fragments that cost more to enter and leave than they save. An
anchor with a trace ends the recording as loop anchors do.

**Installed** stitch traces are root traces anchored at `cont`. They have fast-entry slots
(the loop table of `Code::jit_slot`) and the same retire, blacklist and short-run rules. The
anchor is reached on every return from that call, whether the call started in a trace or in
the interpreter.

**Continuation roots.** The resume point of every `YIELD JS_AWAIT` of a JS async function is
armed as a stitch point when a trace of its code is installed (a root in it, or a trace that
runs its body inline: `Engine::arm_resumes`), so the jobs that resume its coroutine count
down to a recording there. The root frame is the job driver's `GEN` frame, its slots already
copied from the image. A continuation recording of JS coroutine code is exempt from the
`generator fragment` rule: it ends before the frame's next `YIELD` (whose resume point its
stitch link arms in turn) or at its `RETURN`, and the interpreter's handler suspends or
finishes the coroutine. `vm::generator::leave_job` enters such a trace straight from the job
driver (`run_job_traces`): after it activates the next job's frame it claims the trace slot
at the resume point as an anchor would, and when the trace leaves at the job frame's own
`YIELD JS_AWAIT`, `RETURN` or `RETURN_NONE` it steps that instruction (`x2_jit_step`), whose
`leave_job` activates the following job for the same loop. A pending poll, a missing or
timed slot, baseline slots, any other exit, a recording, tracing, stepping or stress
dispatch, and a trace still running in the activation leave the job to the caller's driver.
Their short-run rule counts only what the run costs beyond the round trip
(`spent > 2 * saved + runs * ROUND_TRIP_PICOS`): the alternative is a tier transfer per job.

**Interim policy, until stitching lands:** a recording that would emit a nested-activation
call into Python aborts (`call into Python`). This applies to root loop, side and entry
recordings alike.

### 15.1 Job-ending tails (`Link::JobEnd`)

A continuation root recorded in a plain job frame (flags exactly `INFO_NATIVE_RESUMER |
INFO_JOB_RESUMER`, a coroutine without a frame object) ends the job itself at the frame's
own narrow `YIELD JS_AWAIT` of an exact promise or at its `RETURN`/`RETURN_NONE` of a value
that is no object (`record::job`), instead of leaving for the driver to step the instruction:

- **await**: guards on the operand's type, on the absent frame object and on the image
  capacity (all before the first store), `ASTORE`s of the live slots `[0, live_top)` into
  the image with the barrier, then `js_job_awaits(th, promise, pc, top)`
  (`vm::generator::traced_job_awaits`), which subscribes the await and suspends the object
  as `suspend_job` does.
- **return**: `js_job_returns(th, value)` (`vm::generator::traced_job_returns`), which
  fulfills the driver promise, queues its one reaction, finishes the object and uncounts
  the frame, as `finish` and `asyncfn::job_returned` do.

Each helper checks at run time what the driver checks (the frame flags, the object's kind
and frame object, no recording or tracing function, a draining host with no exit requested,
the promise's state) and that the frame is the one `run_job_traces` entered the trace for
(`JitLocal::job_trace`; the same trace entered by an anchor or by baseline code, or run
under another resumer, has no receiver for the tail). It declines with 0 before any effect
of its own; the guard `NE result 0`, the trace's last instruction, exits through the last
snapshot (`SNAP_DECLINED`, the trace's tail exit): the state before the instruction, which
the interpreter then runs as before. The image stores of a declined await are dead: an
image's slots are not read while its object runs without a frame object.

**The next job.** Having ended the job, the helper goes on as `leave_job_as` and
`run_job_traces` would (`traced_job_next`), with no allocation, safepoint or user code in
between: when no poll is pending (`Thread::pending_poll`), anchors enter traces
(`dispatch::enters_traces`: no recording, tracing, stepping or stress table), and the
microtask at the front of the queue is a resumption (`asyncfn::job_resumption`) whose
frame fits the stack and the recursion limit and whose resume point has a trace slot that
claims (`EntrySlot::try_claim`: room, recursion with the frame counted, untimed entries
left, no local decline; a retired or flushed trace has no slot), it pops that microtask,
installs its async context (`JsHost::enter_job`, as every job), counts the frame, writes
the driver below the header and activates the image at the same BASE
(`host::claimed_resumption`). The microtask is popped only once the claim succeeded, so a
job is never held outside the queue: it is in the queue, or its object runs in the frame.
The helper's result is then that trace's machine-code entry; otherwise it is
`entry::x2_jit_job_ended`, which leaves the entry frame with `EXIT_JOB_ENDED`.

**The tail** is `br result`. Nothing of the trace is live across the helper call but its
result: BASE (the same frame base), TH and sp (the spill base) are what a trace entry
takes, and the engine's `running` count still covers the one `run_claimed` entry, whose
return checks `flush_pending`. The entered trace assumes what an entry through its slot
does: its frame complete in memory at BASE at its anchor, `th.pc`/`th.base` published by
the claim, room for its extent. No slot is written back: the frame is dead, or already
the next job's. A hand-over is counted in the slot's `entries` and uses up an untimed
entry, so the engine still sees a timed run every so often; a pending poll (signals, GC
requests, the periodic poll) ends the chain at the job boundary, where the driver's loop
checks it as before.

On `EXIT_JOB_ENDED`, `run_job_traces` neither steps nor ends the job: `leave_job_as`
finds the microtask that follows. Any other word after hand-overs is that of the trace
that ran last, in the frame then active at the same BASE. The await's resume point is the
trace's stitch point, as for a `Stitch` link. The x86-64 backend has no such tail: its
recordings keep the exit and its helpers decline.

## 16. Trace dependencies (`jit::deps`, ADR 0085)

A recording that relies on a class's version, a dict's keys version or a function's version
registers the object with the engine (`deps::depend`, `deps::guard_version`) instead of
comparing the version in machine code; the object is rooted by the trace.

| Fact | Guarded before | With a dependency |
|---|---|---|
| constructor class, raised class (constants) at V | `type.version == V` | nothing |
| globals / builtins / `__kwdefaults__` keys at V where a name's absence is relied on (`guard_keys_version`) | `dict.keys_version == V` | nothing |
| an entry of the globals (or of the builtins) / a module namespace loaded where it is at V (`guard_entry_layout`) | `dict.keys_version == V` | nothing: a *layout* dependency |
| inlined defaults of a function at V | `func.version == V` | nothing |
| an inlined function's code (`__code__`, defaults, closure) at V (`Recorder::push`) | `func.version == V` | nothing |
| an initialized JavaScript `const` binding's contents X (`access::load_cell`, `CellDesc.constant`) | `cell.contents == X` | nothing |

Values of globals, builtins and module attributes stay slot loads with their identity or kind
guard (value stores bypass the dict API). A non-constant receiver's class keeps its version
guard (`guard_type_version`, also for a class receiver's own version): `hdr.type == K`
would cost more instructions (a 64-bit address to materialise) than the version compare.

- **Hooks** (objects, vm): `Rt::jit_dep_changed(object)` (hook `Rt::set_jit_dep_hook`,
  installed by `jit::install`) is called by `slots::type_modified` for every class whose
  version changes, by a dict marked with `dict::watch_keys_for_jit` (`MODE_JIT`) once when its
  keys version is dropped (the mark is cleared), and by `vm::function::{set_field, set_code,
  redirect}` when a function's version changes. The hook takes `&Rt` and must not allocate on
  the GC heap, run Python or raise. It is told what changed (`objects::JitDepChange`): a change of
  a marked dict's own table that moves no entry and changes no value reports `EntriesKept`
  (`Rt::jit_dep_entries_kept`) and keeps the mark: a key appended without a rebuild, and
  JavaScript descriptor metadata (`dict::invalidate_keys_metadata`: a key's attributes, the
  prototype, extensibility; an accessor reports `Changed` first), and a growth that keeps
  every entry's index (a dict filled without deletions; the buffer may move, which compiled
  loads read through the dict). A compact, detached or projected dict, and every other key change,
  reports `Changed`.
- **Layout dependencies.** A load of an entry the namespace holds (a global found in the
  globals, a name found in the builtins, a module attribute) does not rely on the key set,
  only on the entry staying where it is (`deps::depend_layout`, registered under the dict's
  address tagged `deps::LAYOUT`). `EntriesKept` invalidates only the key-set dependents (a name
  found in the builtins relies on its absence from the globals, which an append can end);
  `Changed` invalidates both. The first touch of a lazy JavaScript global (`performance`,
  `TextEncoder`: `lazy_globals::resolve` installs it into the global object) or a Python
  module's new global thus leaves the traces loading the namespace's other entries valid.
  A loop root that calls checks a layout entry again in place instead of the keys version
  (`access::guard_entries_in_place`: per dict, `dict.keys_version` is not the uncacheable
  mark (a lazy-import object stored over an entry), `dict.mode` keeps an embedded table of
  the same entry layout and `dict.entries_len` is past the entry; the entry's key word holds
  its key, which a removal overwrites with a hole); a compact dict's entry and a detached
  table's (read through `dict.table`) are checked by the keys version. An append to a
  detached globals dict therefore invalidates the traces that load its entries, where an
  embedded table keeps them.
- **Cells.** Bytecode never stores into an initialized `const` cell, but Python can
  (`cell_contents`, `PyCell_Set`, a frame's locals): those stores go through
  `vm::cell::set_external`, which calls the hook for the cell, so a trace holding the old
  contents is invalidated. Bytecode stores do not call it (they never reach such a cell).
- **Where.** `deps::depend` agrees only where an invalidation closes every way into the
  code (`deps::Entry`): from the start of a root trace (entry, stitch or loop) whose exit 0
  is its first instruction's snapshot and restores nothing (`Patched`; an entry trace's exit 0
  resumes at pc 1, after `ENTER`) or of a side trace linked into its parent's exit stub
  (`Unlinked`), up to the first `CALLS` with store/Python effects or `CALLG` in the IR.
  Everywhere else (past that call, side traces entered through a fast exit block's tail:
  `Checked`) the version guards stay. Code the trace itself calls can change an object while
  the trace runs, which no invalidation stops: within an iteration every use after the first
  `CALLG`/`CALLS` is guarded (above), and a loop root that recorded such a call guards each
  registered version again at its header before closing (`Recorder::recheck_dependencies`,
  the header's snapshot), so the copied loop body checks them at the end of every iteration
  for the next one's uses; other threads, signals and finalizers act only at polls and exits,
  which leave the trace (re-entry meets the patched entry).
- **Invalidation** (`Engine::invalidate`): the dependents are marked invalid; a root's anchor
  and fast-entry slot are unpatched (penalised re-arm, no retirement counted) and its entry
  is patched into a jump to its exit stub 0, which the links into it then take through a fast
  exit block (its anchor is released) until the anchor's next root adopts them, as it adopts
  a retired root's; a side trace is unlinked from its parent exit
  (`unlink_side(side, false)`: the exit may grow a new side trace). An entry that cannot be
  patched or a side trace that cannot be unlinked flushes the engine. Installs are refused
  with `dependency changed` when a dependency changed during the recording or a side trace's
  parent was invalidated.
- **Policy.** An object that invalidated traces `deps::UNSTABLE_AFTER` (2) times is guarded by
  version again. A flush refuses a recording in progress that registered dependencies and keeps the
  table until the code is freed.
- **Shrink flag.** Typed-array views recorded before any call rely on no buffer having shrunk
  (jit-ir.md, typed-array views apart): like a dependency, a loop root that recorded a call
  reads the process-wide flag again at its header, since the call may have shrunk a buffer.
  `Stats::invalidated` counts invalidated traces; `--jit-dump=trace` prints `invalidate trace
  N`. `X2_JIT_NODEPS=1` disables dependencies.
- **Tests:** the `deps` unit tests of the `jit` crate, its `deps` integration test, corpus
  `t7/programs/jit_deps_{class,namespace,signal}_changes.py` (feature `invalidation`).
