# Code generation and opcode semantics

Covers what every opcode does at run time (Part 1), how every Python 3.14 construct is
lowered to those opcodes (Part 2), and the compiler modules that do the lowering (Part 3).

Crates that must obey this contract: `compiler` (all of Part 2 and 3), `vm` (every handler,
the unwinder, calls, generators), `objects`/`builtins` (`__build_class__`, `super()`,
function, code, cell and generator objects).

Read together with [abi.md](abi.md) (instruction words, the opcode table, roles, `CmpFlags`)
and [frames-calls.md](frames-calls.md) (F1–F8). Where this document and `reports/` disagree,
this document wins.
Python behaviour is CPython 3.14.6's; every message quoted here was taken from the oracle.

Notation. `R[i]` is frame slot `BASE + i`. `K[i]` is constant `i` of the running code.
`X` is the instruction's X word. A, B, C, D are the operand fields after `WIDE` widening. "The
compiler guarantees" means the verifier (Part 3, P5) rejects code that breaks the rule, so a
handler may rely on it without checking. "Raises" means: store the exception in `th.exc`,
return `Ctl::Raise`. "May run Python" means the handler must save `th.pc`/`th.base` first
(D2) and must reload anything cached from the frame afterwards.

---

## Part 1 — Opcode semantics

### 1.1 The frame

```text
BASE-4 .. BASE-1   header (F1–F4): caller_base, ret, func, info
BASE+0             slot 0
  …                fixed slots 0 .. nlocals: parameters, other locals, cells, hidden slots
BASE+nlocals       temporaries, up to framesize
```

**Reserved slots.** `CodeUnit::param_base()` = `resumable + !OPTIMIZED`: 1 for the three kinds
of code below, 2 for a top-level-await module (a module body with `COROUTINE`, `Options::top_level_await`),
whose slot 0 is the coroutine and slot 1 the locals mapping, and 0 otherwise. Name
operations (`LOAD_NAME`, `STORE_NAME`, `DELETE_NAME`, `LOAD_LOCALS`, `IMPORT_STAR`, the
locals of `LOAD_FROM_DICT_OR_*` in class bodies) read the locals mapping from slot
`param_base - 1` of non-`OPTIMIZED` code (slot 0 except in a top-level-await module):

| Code | Slot 0 holds | Put there by |
|---|---|---|
| resumable (`GENERATOR`, `COROUTINE` or `ASYNC_GENERATOR` flag) | the generator / coroutine / async-generator object | the call that creates it (§1.6) |
| module body (no `OPTIMIZED` flag) | the locals mapping: the module dict, or `exec`'s separate locals | the module runner (§1.7) |
| class body (no `OPTIMIZED` flag) | the class namespace returned by `__prepare__` | `__build_class__` (§1.7) |

Parameters occupy slots `param_base .. param_base + param_count`, in `co_varnames` order
(positional-only, positional, keyword-only, `*args`, `**kwargs`). `param_count()` counts
`*args`/`**kwargs`. `slot_names[i]` names every fixed slot (`.generator`, `.locals` for
the reserved ones). Class and module bodies take no parameters (`argcount` 0); their reserved
slots are not parameters.

**Globals and builtins** come from the function in `BASE-2`: a `Function` stores `globals`
(an exact dict) and `builtins` (resolved once, at `MAKE_FUNCTION` or by the runner:
`globals['__builtins__']`, a module → its dict, a dict → itself; absent → the interpreter's
builtins dict).

**Fixed and temporary slots.** `ENTER` sets slots `param_base + param_count .. nlocals` to
`UNBOUND`; temporaries are never read before the compiler writes them. Stale words above
`nlocals` are harmless (F1).

**Cells.** A `CellDesc` with `CellSource::Slot(s)` names the cell object in `R[s]` (created by
`MAKE_CELL`); `CellSource::Closure(i)` names entry `i` of `func.closure` (a tuple of cells).
A JavaScript lexical loop can use `CellSource::LazySlot(r)`: `R[r]` stores the raw binding
until `CELL_REF` first exports it to a closure. Subsequent accesses use that same cell until
the loop starts a new lexical environment. A lazy slot cannot alias another cell descriptor.
A JavaScript closure can capture a value instead: `CellSource::Value(i)` names entry `i` of
`func.closure` holding the binding's value itself, in a function without a direct `eval` or
`debugger` anywhere in it, for a binding no closure can see change: a parameter none of the
function's code (nested functions included) writes after its entry, of a function without an
`arguments` object (an argc-only function, below, has none) that makes no closure while
binding its parameters; or a `const` of a declaration
statement (not a loop head or a `switch` case) whose capturing closures, the functions nested
directly in its owner that capture it, all start after the statement and are not hoisted
declarations. Its owner keeps it in a fixed slot and passes the value where `CELL_REF` would
pass a cell; only `LOAD_CELL` (the value) and `CELL_REF` (the value again, for a nested
closure) may name it. `dis` prints `value closure i`.
The `U` operand indexes `code.cells`. Slot cells come first, closure cells after, in closure
order: the order in which `MAKE_FUNCTION`'s spec window supplies them (§1.5).

**Shared environments (JavaScript).** A function whose code makes two or more closures over
bindings that have one instance per activation keeps one closure tuple per activation, its
*environment*, in a hidden fixed slot (`.env`, unbound at entry, kept across suspension like
any live local). Each such closure takes that tuple as its `func.closure` and names its free
variables by the tuple's indices, so in JavaScript code the closure entries of `code.cells`
are distinct but need not be consecutive or start at 0, and `func.closure` can be longer than
the function's free-variable list (`co_freevars` and a frame's `f_locals` list only the
variables the function itself references). A closure shares its parent's environment when
every binding it captures is either captured by the parent too (it comes from the parent's
own closure) or owned by the parent and declared outside every loop of it (a loop head's
bindings and anything declared in a scope nested in a loop body are per iteration, and a
closure of one iteration must not see another's), and neither function has a direct `eval`
or `debugger` anywhere in it. Other closures, and those of a parent with fewer than two
sharing children, take a tuple of their own as before; one function can make both kinds.
An entry holds what a private tuple's would: the binding's cell, or its value
(`CellSource::Value`). The layout is the union of the sharing children's free variables;
entries not yet stored hold JavaScript `undefined`, and no closure that reads them exists
yet. A creation site stores the entries its child reads before making it (the spec's window
and targets, §1.5.2), omitting those an earlier site stored when only straight-line code
lies between the two (no label is bound and no cell of the entry's binding is made in
between). A lazily compiled function reads the same indices (`LazyCapture::index`).

Python's checks of a code object against a closure follow the layout (`Code::closure_len`,
one past the largest entry the code reads): `function.__code__ = code`,
`types.FunctionType(code, …, closure)` and `exec(code, closure=…)` require exactly
`len(co_freevars)` cells for Python code, as CPython does, and for JavaScript code a closure
with room for every entry the code reads and a cell at each entry it reads as one;
`code.replace(co_consts=…)` lets a JavaScript child code be replaced only by one that reads
no entry the old one does not read the same way.

As in JavaScriptCore and V8, a closure therefore keeps alive every binding a sibling made by
the same activation captured (once that sibling's site ran), not only its own: `WeakRef` and
`FinalizationRegistry` can observe an object staying reachable through a sibling's closure.

**Argument counts.** A JavaScript function whose every reference to its implicit `arguments`
is the object of a `.length` read (not an assignment, `delete`, call or tag target), with no
`debugger` in it or in a function nested in it, is argc-only: its code has
`CodeFlags::JS_ARGC` instead of `JS_ARGUMENTS`, and `arguments.length` compiles to a plain
load of the hidden parameter slot after the formals, which holds the count of explicit
arguments as an int. A direct `eval` references `arguments` itself, so it keeps the object.

`CellDesc.constant` marks a JavaScript `const` binding's cell (slot, lazy slot or closure):
once initialized, no bytecode stores into it again, so the JIT may hold its contents as a
constant (jit.md §16). The code cache stores it as bit `0x80` of the cell's source tag;
`dis` prints `const` before the source.

Hidden class cells: a class body whose scope needs them has slot cells named `__class__`,
`__classdict__` and `__conditional_annotations__`, created empty by the prologue's
`MAKE_CELL` (§2.1); the class body fills them (§2.5.3).

### 1.2 Thread state the opcodes use

| State | Meaning |
|---|---|
| `th.exc` | The pending exception while unwinding. |
| handled-exception stack | CPython's `exc_info` chain. The thread owns the bottom entry; every running generator, coroutine or async generator pushes its own entry while it runs and pops it when it suspends or finishes (the entry lives in the generator object between runs). `sys.exception()` is the first non-`None` value from the top down. `EXC_ENTER`/`EXC_LEAVE` change the top entry only. |
| `th.poll` | Checked on every taken backward jump (D5): `JMP`, `BR_TRUE`, `BR_FALSE`, `BR_CMP_*`, `ITER_NEXT` with a negative displacement. |

**Raising.** Every exception a handler raises gets, before unwinding starts:
`__context__` = `sys.exception()` unless that is the exception itself (CPython's cycle-breaking
`_PyErr_SetObject` rules), and a traceback entry `(code, pc)` for the current frame, where
`pc` is the start of the raising instruction. `RERAISE` and a bare `raise` (`RAISE` with
C = 0) add neither: the re-raised exception keeps its traceback, which still points at the
original raise in this frame (CPython: a bare `raise` in an `except` block adds no entry for
its own line); frames it then unwinds through add their entries as usual.

**Unwinding.** The unwinder looks up the faulting PC in the code's exception table (entries
are sorted and disjoint, §1.3). On a hit it stores the exception object into
`R[exc_dst]`, clears `th.exc` and continues at `target`; it changes no other register.
On a miss it pops the frame (decrementing `th.depth`): a `PY` frame continues unwinding in the caller with faulting PC
`ret - 1` (inside the call instruction, which is how the caller's table is keyed; its traceback
entry uses that call's start); `ENTRY` returns the error to Rust; `GEN` finishes the generator
with the exception (§1.6).

### 1.3 Code-unit tables

| Table | Rule |
|---|---|
| `exceptions` | `{start, end, target, exc_dst}`: instructions with `start <= pc < end` are covered; the innermost region wins and regions are already flattened, so at most one entry covers a PC. `exc_dst` is a register. |
| `positions` | Runs: entry `i` covers PCs from `pc[i]` up to the next entry's `pc`. Line 0 = no position (traceback prints no line). |
| `loops` | Loop-header PCs: exactly the targets of backward jumps (a `loop_label` that no backward edge reaches, as in `while True: return`, is not listed). Reserved for hot counters (jit-room.md). |
| `sites` | `attr[i]`, `global[i]`: the name a site's instruction uses. `call[i].kwnames`: the `KwNames` constant of a `CALL_KW` or keyword-bearing `CALL_METHOD` site, `None` otherwise. `iter[i]`: `IterSite::For`, `AsyncFor` or `YieldFrom`. `item` count. |
| `docstring` | The constant `MAKE_FUNCTION` copies into `__doc__` (`None` → `__doc__` is `None`). |
| `live_tops` | The live-top table, below: one `u16` per code word, or empty. |

#### 1.3.1 Live tops: which registers the collector scans

`live_tops[w]` is the **live top** of the instruction containing code word `w` (its `WIDE`
prefix, core word and X word all carry the same value), written `top(pc)`: the number of
leading frame registers `R[0 .. top)` that may hold a live value while that instruction
executes. The collector scans only those; registers at or above it are dead there.
`compiler::live_tops(&CodeUnit)` computes it (the emitter fills every compiled unit); an empty
table is computed on first use by the VM, with `framesize` as the fallback if it cannot
analyze the code. When a stack scan is the first user of both tops and precise collector
sets, it derives both from the same backward fixed point.

Guarantees, for every instruction (violating one is a lost object):

1. `nlocals <= top(pc) <= framesize`. The *top* always covers every fixed slot (named
   locals, cells, hidden slots and reserved `.generator`/`.locals` slots). Python
   introspection can read them at any time; a Python local keeps its object alive until
   rebound, deleted or its frame released. Precision below `nlocals` for eligible JS
   code is a separate per-PC mask, described under “Collector sets”.
2. Every register the instruction reads or writes is below `top(pc)`: operands by their
   roles in the opcode table, whole windows (a call's callee `B-2`, receiver/`NoSelf`,
   arguments, `CALL_EX` packs, and the four header slots `B-4 .. B` the vm fills at the
   push), multi-register outputs (`UNPACK*`, `W_PAIR`, `LOAD_METHOD`), and the implicit
   registers: `DICT_MERGE` reads `R[A-3]` (the callee, for messages); a delegated `YIELD`
   reads `R[A-1]` (the delegate, which `throw`/`close` reach while suspended);
   `MAKE_FUNCTION` reads its spec window `R[base .. base + inputs + cells]` and, with an
   environment spec, the environment's slot (it also writes that fixed slot). Operands the
   vm ignores are not counted: `RAISE` reads A only with `RAISE_EXC` and B only with
   `RAISE_CAUSE`; `ASSERT_FAIL` with `ASSERT_NO_MESSAGE` reads nothing; `IMPORT_FROM` reads
   `R[A+1]` and writes `R[A]`.
3. Every temporary that some path from this instruction reads before writing is below
   `top(pc)`. The paths are: fall-through (`ITER_NEXT` writes A only on its jump, `SEND` on
   both edges, `AITER_NEXT` only on fall-through), jumps, the exception edge of every
   instruction inside an exception-table entry (the unwinder writes only `exc_dst`), and the
   implicit edge of a delegated `YIELD` to its loop's `done` (writing A) that a `throw`
   ending the delegate takes. So a handler's target covers `exc_dst` and everything the
   handler reads; a `YIELD` covers what a resume, `throw` or `close` reads there (`A-1`, `B`,
   the delegation loop's registers and everything live across the yield); a call covers
   every value an enclosing expression still needs.

The table comes from a backward may-liveness analysis over the encoded code (not from the
register allocator), so it is exact for the code as emitted: `top(pc)` = max(`nlocals`,
one past the highest temporary live into the instruction, one past the highest register it
touches). Example (`def f(o): g(o); h()`): `g`'s window holds a copy of `o` in its argument
slot `B`; `h()` reuses the same window base with no arguments, so `top` at its `CALL` is `B`
and the dead copy is not scanned (after `del o; gc.collect()` the object is collected).

**Collector use** (vm.md has the details): the running frame uses `top(th.pc)`; a frame
suspended at a call uses `top(ret - 1)` (the call's X word) capped at the callee's header
`B-4`, since the window from there belongs to the callee frame; a suspended generator image
uses `top` of its `YIELD`. A frame whose pc is not inside its own code (pushed from Rust or
resumed but not yet at an instruction) is scanned up to `max(framesize, nargs)`. At every
collection the vm overwrites with `None` every stack slot it does not scan (above each
frame's top up to the next frame's header, above the innermost frame up to the high-water
mark) and `YIELD` copies only `R[0 .. top)` into the image, `None` above. Hence the stack
invariant: every slot holds a value written since the last collection, a value that
collection reported, or `None`; a too-small top shows up as a wrong `None` (under
`--gc-stress`), and the compiler's duty is exactly guarantee 3: never read a register above
the top of an instruction it has passed since writing it. The verifier's `live` rule checks
this (Part 3, P5).

**Collector sets** (`compiler::collector_sets`, used by `vm::frame::report_stack` for a frame
executing the instruction at its pc; computed lazily per code object on first need). Within the
top, the collector reports only the registers that can matter while that instruction runs:

    collector(pc) = fixed(pc) ∪ temporary_set(pc)
    temporary_set(pc) = live-in(pc) ∪ reads(pc) ∪ writes(pc) ∪ header(pc), slots ≥ nlocals
                        minus a call's own result register A, unless the call also reads A

The collector overwrites every other temporary below the top with `None`. **A call's temporary
result register is not scanned while the call runs:** the vm writes A only after the callee returns (or, for a
class call with a Python `__init__`, when the `CONT_INIT` frame returns), so its old value
(typically a returned callee's local left in a reused window) is dead. Everything else stays a
root, for these reasons:

- **fixed slots `[0, nlocals)`**: always in Python. By default eligible ordinary JS
  functions use a second, lazily cached backward-dataflow mask over the fixed prefix.
  A collection can clear a binding to `UNBOUND` if no continuation of the instruction
  (including a handler or a `finally` block) can read its current value. Captured cell
  slots are never cleared by last use. Slots required by the currently executing
  instruction and its exceptional successors are retained, even where a normally
  returning call would replace them. An unknown PC or unavailable analysis retains
  the whole prefix. The same policy applies to interpreter, baseline and trace frames.
  A safepoint inside an instruction retains its outputs because a helper may already
  have written one. A side exit replaying that instruction needs its **inputs**, not
  the old occupants of write-only destinations. Sparse differences from the same
  dataflow result distinguish the two, including old destination values a handler can
  read on failure. Trace snapshots omit dead fixed slots; ordinary execution does not clear them at
  death points. An `f_locals` proxy filters physical JS slots through this same mask
  so a trace exit cannot expose a previous occupant of an omitted slot. Thus Python's
  `sys._getframe().f_locals` may omit an in-scope JS binding after its last use, even
  before a collection. **`--js-keep-dead-locals`** disables last-use pruning for the
  interpreter and both JIT tiers: Python sees every initialized, still-in-scope binding.
  Direct eval, `debugger`, `arguments`-observing functions, async functions, generators
  and code implementing a module/class namespace do not use last-use pruning (`with`
  statements are not supported by the JS frontend). In either mode the JS frontend still
  emits `CLEAR` for uncaptured lexical bindings leaving scope (including jumps,
  exception edges and entry to a fresh loop iteration);
- **live-in(pc)**: every value some path from here reads before writing, the exception edges
  (handler reads, minus `exc_dst`, which the unwinder writes) and delegation exits included:
  this covers `with`/`for` iterator slots, handler value slots and loop-carried values;
- **reads and writes of the instruction itself**: a handler may write an output (or part of a
  multi-register output: `UNPACK*`, `LOAD_METHOD`, `W_PAIR`) and then allocate before it
  completes, and its slow path re-reads its inputs; `--step-reenter` and `--deopt-stress`
  re-execute an instruction from its start, so its reads must survive;
- **a call's header `B-4 .. B` and argument window**: the callee `B-2`, the receiver or
  `NoSelf` slot of `CALL_METHOD` and the arguments are reads; `[B-4, B-2)` and the `INFO`
  word `B-1` are cleared by the call-header rule (only a pushed callee writes them; a native
  callee leaves an earlier callee's local there, which kept it alive across `gc.collect()`);
- **frames suspended in a call** (`ret - 1`): the collector set of the instruction containing
  that word (`LiveSets::row_containing`): the call's reads and writes minus its result, and
  for a call-family instruction its whole header `B-4 .. B` (the call-header clearing applies
  only to the running frame), so a `CONT_INIT` caller's kept instance in `R[B-3]` stays a
  root; the window from the callee's header up belongs to the callee frame (cut at its
  header as before), and a continuation frame's saved words below that header stay roots.
  One header word is cleared: a plain Python callee of a `NO_SELF` `CALL_METHOD` starts at
  `B+1`, so `R[B-4]` stays below the cut, written by no push, holding an earlier call's word;
  a stale temporary of an earlier, finished callee (its locals left in the reused window) is
  cleared;
- **frames whose pc is not inside their own code**, and code without sets: the live top
  applies (unchanged);
- **suspended generators**: their images are copied up to the `YIELD`'s top, unaffected;
- **JIT traces**: a helper or `CALLG` publishes an instruction start as `th.pc` (inside inlined
  frames the loop frame's call X word: the call's own set). A register outside the
  collector set at the published pc is not read by any later bytecode before being written,
  so an exit resuming at a later pc either finds it unchanged and dead, or restores it from its
  snapshot (written registers are always snapshot entries).

A register outside the set that some later step does read shows up as a wrong `None` under
`--gc-stress`, exactly like a too-small top.

**Encoding and size.** Measured on the CPython 3.14 stdlib (655 files, 20,659 code units,
652,226 instructions, 774,089 code words = 3.10 MB of code) with an exact model of this
analysis over `x2 --dump=bc`: the top changes 374,048 times (0.57 per instruction), so a
run table of `(u32 pc, u16 top)` costs 3.0 MB (97 % of the code) and a lookup is a binary
search, while one byte per word costs 774 KB (25 %) with an O(1) lookup at any word,
including `ret - 1`. Only 27 units have `framesize > 255`. `CodeUnit` carries `Vec<u16>`;
the runtime `Code` stores one `u8` per word when `framesize <= 255`, else one `u16`. Nothing
is read on any hot path: the table is consulted once per frame per collection.

#### 1.3.2 Live sets: per-instruction live registers

`compiler::live_sets(&impl LiveCode) -> Option<LiveSets>` exposes the fixed point behind the
live tops per instruction instead of reduced to a top. `LiveCode` is the read-only view the
analysis needs (canonical words, `nlocals`, `framesize`, exception table, loop headers, and
`function_spec(k)` for `MAKE_FUNCTION`'s spec constant); `CodeUnit` implements it, and the
runtime wraps a loaded `Code` (`canon()`, `exceptions()`, `loops()`, `function_spec` over
`consts()`) to implement it for the recorder and `_x2.live_sets`. `None` for code the
verifier rejects, and for code whose sets would exceed `MAX_SET_WORDS` words (8 MiB):
instructions times temporaries grows with the square of a body whose temporaries live across
it (a module binding thousands of classes, a display of thousands of calls). Such a code's
collector sets and computed live tops (`bounded_live_tops`) are absent as well: the collector
scans its whole frame, and the recorder gives its loops up (`no live sets`). The runtime keeps
the sets shared (`Code::shared_live_sets`): a recording holds them without copying them.

- Row `i` (`LiveSets::pc(i)` is the instruction's first word, the `WIDE` prefix for a wide
  instruction; `index_of(pc)` maps back) is the set **live on entry**: every fixed slot
  `0 .. nlocals`, plus each temporary some path from the instruction (normal, exceptional
  through the handler's `exc_dst` kill, or a delegation loop) reads before writing it. A
  register the instruction only writes is not in its row. `registers(i)` lists the set
  ascending, `contains(i, r)` tests one register, `temporaries(i)` is the raw bitset (bit
  `b` of word `w` is `r(nlocals + 64w + b)`), `top(i)` is one past the highest member.
- Fixed slots are always members of this general-purpose set: frame introspection
  (`f_locals`, tracebacks, `locals()`), cells (`U` operands address slots implicitly)
  and the namespace slot can read them without register operands. The separate JS fixed-slot
  mask above refines which values collection and deoptimization must preserve.
- `loop_headers()` is `(header pc, row)` per `CodeUnit::loops` entry: the set live around
  the back edge, which is what a trace recorded from that header must keep in its exit
  snapshots.
- The live top of an instruction is `max(top(i), one past every register it touches,
  nlocals)`; the two analyses cannot disagree.

`x2 --dump=live FILE` prints them per unit, children depth-first (`compiler::dump_live`): the
`--dump=bc` header line, `  nlocals=N framesize=M`, one line per instruction
`  PC  OPNAME  {r4, r6-r9}` with the live temporaries (fixed slots are not repeated), and
`  loops: PC {...}, ...`.

### 1.4 Constants

The runtime turns `CodeUnit::consts` into `K` in index order (every entry only refers to
earlier ones):

| `Constant` | `K[i]` |
|---|---|
| `None`, `Ellipsis`, `Bool(b)` | the singleton |
| `Int(Small(v))` | an immediate int, or an exact big int when `v` is outside the immediate range |
| `Int(Big{…})` | an exact big int |
| `Float(bits)` | `Value::from_f64(f64::from_bits(bits))` |
| `Complex{real, imag}` | an exact complex |
| `Str(s)` | an exact str; interned when every code point is an identifier character (CPython's `all_name_chars` rule) |
| `Bytes(b)` | exact bytes |
| `Tuple(items)` | exact tuple of `K[items…]` |
| `FrozenSet(items)` | exact frozenset of `K[items…]`, inserted in order |
| `Slice{start, stop, step}` | `slice(K[start], K[stop], K[step])`; the compiler folds a subscript slice whose present parts are all literals (CPython 3.14: `a[1:2]` → `slice(1, 2, None)`, `a[:]`, `a[1:2, 3]` → `(slice(1, 2, None), 3)`; not `a[::-1]`, whose `-1` is a unary expression, nor `a[x:]`); it is the K operand of `GET_ITEM_K`/`SET_ITEM_K` and may be loaded by `LOAD_CONST` |
| `Code(i)` | the `Code` object for `children[i]` (never visible as a Python value except through `__code__`) |
| `Function(spec)`, `ClassPattern(p)` | runtime-private descriptors; never reach Python code |
| `KwNames(names)` | an exact tuple of the interned names `names[…]` |
| `Template(strs)` | an exact tuple of the strs `K[strs…]` |
| `Intrinsic(k)` | the runtime object of §1.9 |
| `Filename` | the owning code object's `co_filename` at load time (JS import referrer, kept distinct from user string literals so cached modules can be relocated; ADR 0195) |

### 1.5 Opcode semantics

General rules for every handler:

- **H1 read before write.** A handler reads all its operands before it writes any output
  register: a destination may equal an input (`ADDVV r3, r3, r4`).
- **H2 write on success only.** Outputs are written only when the operation succeeds; a
  raising instruction leaves every register unchanged. The compiler relies on this to assign
  locals in place (`x = f()` keeps the old `x` when `f` raises).
- **H3 operand validity.** Register operands are inside `[0, framesize)`; windows and call
  headers fit; `K`, `N`, `U` and site operands index their tables; flags take only the
  values listed here; jumps land on instruction starts. Never re-checked by handlers.
- **H4 no Unbound leaks.** A register operand read as a Python value never holds `UNBOUND`,
  `NO_SELF`, `MISSING` or `ERR`, except where an opcode says so (`LOAD_LOCAL`'s source,
  `DELETE_LOCAL`, `MOVE`, `CLEAR`, `MAKE_CELL`, `CALL_METHOD`'s receiver slot).
- **H5 quickened forms** (`d0`–`dd`) have exactly their canonical opcode's semantics when
  their guards fail; this section only defines canonical opcodes.
- **H6 WIDE** (`00`) is never executed on its own: it and the following core word form one
  instruction with 16-bit A/B/C or 16-bit A and 32-bit D (signed for `Imm`/`Jump`), whose
  semantics are the core opcode's. Its PC is the prefix's.

"Python?" says whether the handler may run Python code (and therefore must follow D2);
"raises" lists the exceptions it can raise itself (any opcode that runs Python can also raise
whatever that code raises).

#### 1.5.1 Frame entry and moves

| Op | Operands | Semantics | Python? / raises |
|---|---|---|---|
| `NOP` | – | Nothing. A line marker (§2.0 "Line markers"): the only instruction of a statement's line, so line events fire for it. | no |
| `ENTER` | – | First instruction of every code object. Checks `BASE + framesize + 4 <= stack_end` (the backstop; the recursion limit is enforced at the frame push, §1.6); sets slots `param_base + param_count .. nlocals` to `UNBOUND`; leaves slot 0 of resumable, module and class code alone. Hook point for tracing. | no / `RecursionError` (Python) or `RangeError` (JS) on stack overflow |
| `MOVE` | A W, D R | `R[A] = R[D]`, raw (the source may be `UNBOUND`: inlined comprehensions save and restore slots this way). | no |
| `CLEAR` | A WB, D CNT | `R[A .. A+D] = UNBOUND`. | no |
| `LOAD_CONST` | A W, D K | `R[A] = K[D]`. | no |
| `LOAD_SMALLINT` | A W, D IMM | `R[A]` = the exact int D. | no |
| `LOAD_NONE` | A W | `R[A] = None`. | no |
| `LOAD_BOOL` | A W, D FLG | `R[A]` = `True` if D = 1, `False` if D = 0. | no |
| `LOAD_COMMON_CONST` | A W, D FLG | `R[A]` = the builtin named by `CommonConst` D (0–4, abi §5). Not shadowable. | no |
| `LOAD_LOCAL` | A W, D R | `R[A] = R[D]`; if `R[D]` is `UNBOUND`: `UnboundLocalError: cannot access local variable 'x' where it is not associated with a value` (`x` = `slot_names[D]`). The compiler emits it whenever it cannot prove the local bound and reads proven locals in place. | no / `UnboundLocalError` |
| `DELETE_LOCAL` | A RW | Unbound → the same `UnboundLocalError`; else `R[A] = UNBOUND`. | no |

#### 1.5.2 Cells and functions

| Op | Operands | Semantics | Python? / raises |
|---|---|---|---|
| `MAKE_CELL` | A RW, D FLG | `R[A]` = a new cell. D = `MAKE_CELL_KEEP` (1): its contents are the old `R[A]` (`UNBOUND` → empty); D = 0: empty. | no |
| `LOAD_CELL` | A W, D U | `R[A]` = contents of cell D. Empty: for a `Slot` cell `UnboundLocalError: cannot access local variable 'x' where it is not associated with a value`; for a `Closure` cell `NameError: cannot access free variable 'x' where it is not associated with a value in enclosing scope` (`x` = the cell's name). | no / those |
| `STORE_CELL` | A U, D R | Cell A's contents = `R[D]` (barrier). | no |
| `DELETE_CELL` | A U | Empty → the `LOAD_CELL` errors; else empty the cell. | no / those |
| `CELL_REF` | A W, D U | `R[A]` = the cell object D itself. | no |
| `MAKE_FUNCTION` | A W, B K, C K | `R[A]` = a new function. `K[B]` is a `Code`, `K[C]` a `Function` spec `{inputs, base, cells}`. The spec's window `R[base ..]` holds, in this order and only if the flag is set: `DEFAULTS` (exact tuple → `__defaults__`), `KWDEFAULTS` (exact dict → `__kwdefaults__`), `ANNOTATE` (callable → `__annotate__`), `TYPE_PARAMS` (exact tuple → `__type_params__`); then `cells` cell objects forming `__closure__` (cell `i` for the child's `Closure(i)`). Name and qualname come from the code; `__doc__` from `code.docstring`; `__module__` = `globals.get('__name__')`; globals and builtins are the running function's. Generator-ness is the code's flag. The compiler guarantees `cells` equals the child's closure-cell count. With an environment (`spec{base rN, cells N, env rS[LEN] at I J …}`, no optional inputs, JavaScript only; §1.2 "Shared environments") `__closure__` is instead the tuple in the fixed slot `R[S]`, made with `LEN` entries of JavaScript `undefined` when the slot is unbound, after window entry `k` is stored at its index, the `k`-th target; every closure index of the child is below `LEN`. | no |

#### 1.5.3 Names

| Op | Operands | Semantics | Python? / raises |
|---|---|---|---|
| `LOAD_GLOBAL` | A W, D I_GLOBAL | Name = `sites.global[D]`. `R[A]` = globals[name] if present, else builtins[name] (a non-dict builtins mapping is read with `__getitem__`, `KeyError` meaning absent); neither: `NameError: name 'x' is not defined`. | only for a non-dict builtins mapping / `NameError` |
| `STORE_GLOBAL` | A R, D I_GLOBAL | globals[name] = `R[A]`. | no |
| `DELETE_GLOBAL` | D I_GLOBAL | Delete globals[name]; absent → `NameError: name 'x' is not defined`. | no |
| `LOAD_NAME` | A W, D N | Only in module and class bodies. The locals mapping is its reserved slot (§1.1; `R[0]` except in a top-level-await module): exact dict → direct lookup; other mapping → `mapping[name]` with `KeyError` meaning absent. Then globals, then builtins. Absent everywhere: `NameError: name 'x' is not defined`. | for a non-dict mapping |
| `STORE_NAME` | A R, D N | `locals[name] = R[A]` (the locals mapping, §1.1) (`__setitem__` for non-dict mappings). | as above |
| `DELETE_NAME` | D N | `del locals[name]`; `KeyError` → `NameError: name 'x' is not defined`. | as above |
| `LOAD_LOCALS` | A W | `R[A]` = the locals mapping (§1.1). Only in code without `OPTIMIZED` (module and class bodies). | no |
| `LOAD_FROM_DICT_OR_GLOBALS` | A W, B R, C N | Name C: `R[B][name]` (mapping protocol, `KeyError` = absent), else globals, else builtins, else `NameError: name 'x' is not defined`. Annotation and type-parameter scopes inside a class use it with `R[B]` = the class namespace. | yes |
| `LOAD_FROM_DICT_OR_DEREF` | A W, B R, C U, X N | Name X: `R[B][name]`, else the contents of cell C; empty cell → the free-variable `NameError` of `LOAD_CELL`. Class bodies use it for free variables (`R[B]` from `LOAD_LOCALS`), class-visible scopes with `R[B]` = the `__classdict__` cell's contents. | yes |
| `LOAD_BUILD_CLASS` | A W, D I_GLOBAL | `R[A]` = builtins `__build_class__` (the site's name is `__build_class__`); missing → `NameError: __build_class__ not found`. | no |

#### 1.5.4 Attributes, items, operators

| Op | Operands | Semantics | Python? |
|---|---|---|---|
| `LOAD_ATTR` | A W, B R, C I_ATTR | `R[A] = getattr(R[B], attr[C])` (`attribute::getattr`). | yes |
| `STORE_ATTR` | A R, B R, C I_ATTR | `setattr(R[B], attr[C], R[A])`. | yes |
| `DELETE_ATTR` | A R, C I_ATTR | `delattr(R[A], attr[C])`. | yes |
| `LOAD_METHOD` | A W_METHOD, B R, C I_ATTR | Method lookup (CPython `_PyObject_GetMethod`): if `type(R[B])` uses the generic `__getattribute__`, the attribute found on the type is a method descriptor (a Python function or a native method descriptor) and no data descriptor or instance-dict entry overrides it, then `R[A]` = that function and `R[A+2]` = `R[B]`. Otherwise `R[A]` = `getattr(R[B], name)` (whatever it is: bound method, plain attribute, class attribute of a type object) and `R[A+2]` = `NO_SELF`. Raises exactly what `getattr` would. `R[A+1]` is not touched. The compiler guarantees `A+2` is a `CALL_METHOD`'s B and `R[B]` was already staged there (so `R[A+2]` overwrites the receiver with itself or `NO_SELF`). | yes |
| `LOAD_SUPER_ATTR` | A W, B R_INTERP, C I_ATTR, X FLG | `super(…).attr[C]` without the `super` object (CPython 3.14 `LOAD_SUPER_ATTR`): `R[B]` the loaded `super`, `R[B+1]`, `R[B+2]` the class and object; X bit 0: 0 `super()`, 1 `super(C, obj)`; X bit 1 (`SUPER_JS`, TypeScript's `super.name`): `JavaScript`'s lookup instead, below. If `R[B]` is the builtin `super`, `R[B+1]` a type, and the instruction has run before or `R[B+2]` is not `None` (CPython specialises after the first execution, and only its generic path treats `None` as an unbound `super`): `descr::super_lookup` (the `super(type, obj)` check, the MRO after the class, descriptors bound to the object, or to nothing when the object is the class; a name no later class has: a real `super` object's attribute). Otherwise call `R[B]` with no arguments (X 0: the frame-aware `super.__init__` reads `__class__` and the first argument of the running frame) or with `R[B+1]`, `R[B+2]`, and `getattr` the result. | yes |
| `LOAD_SUPER_METHOD` | A W_METHOD, B R_INTERP, C I_ATTR, X FLG | As `LOAD_SUPER_ATTR` for `super(…).m(…)` (F6): a method descriptor found for an instance goes to `R[A]` unbound with the object in `R[A+2]`; anything else to `R[A]` with `NO_SELF` in `R[A+2]`. With `SUPER_JS` (both opcodes; `R[B+1]` a type): the class body method `js_runtime::super_method` finds (Python's MRO through unreparented JS classes only), else `js_runtime::super_get`: `[[Get]]` from the `[[Prototype]]` of the home object (`R[B+1]` when the object is it or a subclass, else its prototype) with the object as receiver, then Python classes a JS class extends, else `undefined`; the value unbound. The method form puts the object in `R[A+2]` when the callee takes `this`: a JS function by `js_runtime::binds_receiver`, anything else also as a method descriptor. | yes |
| `GET_ITEM` | A W, B R, C R, X I_ITEM | `R[A] = R[B][R[C]]` (`container::getitem`). | yes |
| `SET_ITEM` | A R, B R, C R, X I_ITEM | `R[B][R[C]] = R[A]`. | yes |
| `DEL_ITEM` | A R, B R, X I_ITEM | `del R[A][R[B]]`. | yes |
| `GET_ITEM_K` | A W, B R, C K, X I_ITEM | `R[A] = R[B][K[C]]`. | yes |
| `SET_ITEM_K` | A R, B R, C K, X I_ITEM | `R[B][K[C]] = R[A]`. | yes |
| `POS` `NEG` `INVERT` | A W, D R | `R[A]` = `+R[D]` / `-R[D]` / `~R[D]` (`number::unary_op`). | yes |
| `NOT` | A W, D R | `R[A]` = `not R[D]` (exact bool; `number::truthy`). | yes |
| `BOOL` | A W, D R | `R[A]` = `bool(R[D])` without a name lookup. | yes |
| `CMP_EQ` … `CMP_GE` | A W, B R, C R | `R[A]` = the rich-comparison result of `R[B] op R[C]` (any object). | yes |
| `CMP_K` | A W, B R, C K, X FLG | The same rich, identity or membership result as `CMP_*`; X specifies the comparison and whether `K[C]` is the left operand. | yes |
| `CMP_IS`, `CMP_IS_NOT` | A W, B R, C R | Identity (bit equality, V6); exact bool. | no |
| `CMP_IN`, `CMP_NOT_IN` | A W, B R, C R | `R[B] in R[C]` (`container::contains`), exact bool (negated for `NOT_IN`). | yes |
| `<op>VV` | A W, B R, C R | `R[A] = R[B] op R[C]` (`number::binary_op`; `POW` with modulus `None`). | yes |
| `<op>VK` | A W, B R, C K | `R[A] = R[B] op K[C]`. | yes |
| `<op>KV` | A W, B R, C K | `R[A] = K[C] op R[B]` (the constant is the **left** operand). | yes |
| `I<op>VV`, `I<op>VK` | as VV / VK | `R[A]` = the in-place result `R[B] op= R[C]` / `K[C]` (`number::inplace_op`); storing it back is a separate instruction. | yes |

#### 1.5.5 Branches and iteration

| Op | Operands | Semantics | Python? |
|---|---|---|---|
| `JMP` | D J | `pc += D`. Polls when D < 0. | no |
| `BR_TRUE`, `BR_FALSE` | A R, D J | Truth of `R[A]` (`number::truthy`); jump when true / false. | yes |
| `BR_CMP_VV`, `BR_CMP_VK` | A R, B R/K, C FLG, X J | As abi §5.5: compare with `CmpFlags` C (`IS`/`IS_NOT` by identity, `IN`/`NOT_IN` by membership, the others by rich comparison followed by its truth); jump by X when the truth is the flags' sense. `R[A]` is the left operand unless `BR_CMP_VK` sets bit 4 (`K[B] op R[A]`). | yes |
| `GET_ITER` | A W, D R, X I_ITER | `R[A] = iter(R[D])` (`container::iter`). Site kind `YieldFrom` (§1.3): if `R[D]` is a coroutine, then if the running code has CPython's `CO_ITERABLE_COROUTINE` flag (set at run time by `types.coroutine`) `R[A] = R[D]`, else `TypeError: cannot 'yield from' a coroutine object in a non-coroutine generator`. | yes |
| `ITER_NEXT` | A W, B R, C I_ITER, X J | **The loop's back edge.** `v = next(R[B])` (`container::next`; a `StopIteration` raised by `__next__` means exhausted). Has an item: `R[A] = v`, jump by X (back to the loop body; polls). Exhausted: no write, fall through (to the `else` clause or past the loop). The quickened `ITER_NEXT_LIST/TUPLE/RANGE` keep this sense. | yes |
| `GET_AITER` | A W, D R, X I_ITER | `R[A] = type(R[D]).__aiter__(R[D])`. No `__aiter__`: `TypeError: 'async for' requires an object with __aiter__ method, got T`; result without `__anext__`: `TypeError: 'async for' received an object from __aiter__ that does not implement __anext__: T`. | yes |
| `AITER_NEXT` | A W, B R, C I_ITER, X J | **Not an await (see §1.10).** Calls `type(R[B]).__anext__(R[B])`. If that call raises `StopAsyncIteration` (synchronously): discard it, jump by X (the loop exit). Otherwise `R[A]` = the **await iterator** of its result, as `GET_AWAITABLE` computes it, except that a non-awaitable result raises `TypeError: 'async for' received an invalid object from __anext__: T`. The compiler drives `R[A]` with the delegation loop (§1.6) and catches `StopAsyncIteration` raised while awaiting with an exception region (§2.3.13). | yes |

#### 1.5.6 Calls

The window of a call at B (F2): callee in `R[B-2]`; `R[B-4]`, `R[B-3]`, `R[B-1]` free for
the header; arguments from `R[B]`. The compiler guarantees that nothing it still needs lives
at or above `B-4`.

| Op | Operands | Semantics |
|---|---|---|
| `CALL` | A W, B CALL_ARGS, C CNT, X I_CALL | Call `R[B-2]` with the C positional arguments `R[B .. B+C]`. |
| `CALL_KW` | A W, B CALL_ARGS, C CNT, X I_CALL | `kw = K[sites.call[X].kwnames]`, an exact tuple of `k` interned strs (`k <= C`). Call `R[B-2]` with positional `R[B .. B+C-k]` and keyword `kw[i] = R[B+C-k+i]`. The compiler never emits duplicate names. |
| `CALL_METHOD` | A W, B METHOD_ARGS, C CNT, X I_CALL | After `LOAD_METHOD B-2, …`: if `R[B]` is `NO_SELF`, call `R[B-2]` with `R[B+1 .. B+1+C]` (F6: copy the callee to `R[B-1]` and build the header for `BASE = B+1`); else call `R[B-2]` with `R[B .. B+1+C]` (receiver first, C+1 arguments). If the site supplies `k` keyword names, named values are `R[B+1+C-k .. B+1+C]`. The receiver, if any, is positional. |
| `CALL_EX` | A W, B EX_ARGS, C R_PACKS, X I_CALL | Call `R[B-2]` with positional arguments `*R[C]` and keyword arguments `**R[C+1]`. `R[C]` is an exact tuple, an exact list (converted, cannot fail), or any other object, converted with `tuple()`: not iterable → `TypeError: f() argument after * must be an iterable, not T`. `R[C+1]` is `None` (no keywords) or an exact dict with str keys built by `DICT_MERGE`. The compiler always stages the packs as the window's two arguments: `C == B`. |

All four: result to `R[A]` (H2); `A <= 65535` (it is the frame's `ret_dst`). The callee and
arguments may be any objects (`call::call`).

- **Python function callee** (exact `Function`): write the header at `B' = B` (or `B+1` for
  `NO_SELF`): `R[B'-4]` = caller base, `R[B'-3]` = `FrameRet(pc after the call, PY)`,
  `R[B'-2]` = the function, `R[B'-1]` = `FrameInfo(ret_dst = A, flags, nargs)`, then `BASE += B'`
  and bind (F7). The arguments are already in place for the exact-arity path; the binder
  rewrites the parameter area for everything else. Binding errors are CPython's (`f() missing 1
  required positional argument: 'x'`, …) raised at the call (`pc` of the call instruction).
  A resumable callee is bound into a fresh slot image instead (§1.6) and the call's result is
  the new generator; no frame is pushed.
- **Anything else**: `call::call(rt, R[B-2], args, kwnames)` natively with `args` pointing at
  `R[B]` (`R[B+1]` for `NO_SELF`); the result goes to `R[A]`.
- **Message names** (`f()` in the messages above and in `DICT_MERGE`): `{module}.{qualname}()`
  where `module = callee.__module__` if it is a str other than `'builtins'`, else just
  `{qualname}()`; a callee without `__qualname__` prints `str(callee)` with no `()`.
  Oracle: `mod1.C.m() argument after ** …`, `print() argument after ** …`,
  `3 argument after ** …`.

`RETURN A` (`R[A]`) and `RETURN_NONE` follow F4: write the result to `caller_base[ret_dst]`,
restore `BASE`, `PC`, `KBASE`, decrement `th.depth`. In an `ENTRY` frame they leave the driver with the result; in a
`GEN` frame they finish the generator (§1.6).

#### 1.5.7 Containers, unpacking, strings

| Op | Operands | Semantics | Python? / raises |
|---|---|---|---|
| `BUILD_LIST`, `BUILD_TUPLE`, `BUILD_SET` | A W, B RB, C CNT | `R[A]` = new exact list / tuple / set of `R[B .. B+C]` (set: inserted in order, hashing may run Python). C may be 0 (B is then any register). | set: yes |
| `BUILD_DICT` | A W, B RB_PAIRS, C CNT | `R[A]` = new exact dict from the pairs `(R[B+2i], R[B+2i+1])` inserted in order; a later key wins. | yes |
| `BUILD_DICT_SHAPE` | A W, B RB, C CNT + X:K | New exact dict with keys from `K[X]`'s `DictShape` and values from `R[B .. B+C]`. A prepared layout shares keys and indices, never values. | no for the literal string layout; replaced keys may hash or compare |
| `BUILD_STR` | A W, B RB, C CNT | `R[A]` = concatenation of the exact strs `R[B .. B+C]` (compiler guarantees exact strs: `FORMAT_VALUE` results or `str` constants). C = 0 gives `''`. | no |
| `BUILD_SLICE` | A W, B RB, C CNT | C ∈ {2, 3}: `R[A] = slice(R[B], R[B+1][, R[B+2]])`. | no |
| `LIST_APPEND` | A R, D R | `R[A].append(R[D])`; `R[A]` is an exact list the compiler built. | no |
| `TRY_COUNT_RANGE_BIT` | A RW, B R, C FLG + J | Guarded cardinality for §2.2.8: `R[A]` is builtin `len`, `R[B]` an exact range, `C = bit \| ((46 - item_bits) << 6)`. On success replace the callable in A with the count and jump; otherwise fall through with A unchanged. | no |
| `SET_ADD` | A R, D R | `R[A].add(R[D])`; `R[A]` an exact set. | yes (hash) |
| `DICT_SET` | A R, B R, C R | `R[A][R[B]] = R[C]`; `R[A]` an exact dict. | yes (hash/eq) |
| `LIST_EXTEND` | A R, D R | `R[A].extend(R[D])`; not iterable → `TypeError: Value after * must be an iterable, not T`. | yes |
| `SET_UPDATE` | A R, D R | `R[A].update(R[D])`; not iterable → `TypeError: 'T' object is not iterable`. | yes |
| `DICT_UPDATE` | A R, D R | `R[A].update(R[D])` (mapping protocol: `keys()` then `__getitem__`); not a mapping → `TypeError: 'T' object is not a mapping`. | yes |
| `DICT_MERGE` | A R, D R | Merge mapping `R[D]` into the keyword pack `R[A]`. The compiler guarantees `R[A]` is the second pack slot of a `CALL_EX` window, so the callee is `R[A-3]` (for messages). Not a mapping: `TypeError: f() argument after ** must be a mapping, not T`; a non-str key: `TypeError: keywords must be strings`; a key already present: `TypeError: f() got multiple values for keyword argument 'k'`. | yes |
| `UNPACK` | A WB, B R, C CNT | Unpack exactly C items of `R[B]` into `R[A .. A+C]` (written only after all are fetched). Not iterable: `TypeError: cannot unpack non-iterable T object`; too few: `ValueError: not enough values to unpack (expected C, got n)`; too many: `ValueError: too many values to unpack (expected C, got n)` when `len()` is available (list, tuple), else `ValueError: too many values to unpack (expected C)`. | yes |
| `UNPACK_EX` | A WB_UNPACK_EX, B R, C CNT, X CNT | C leading items, a new list of the middle, X trailing items, into `R[A .. A+C+1+X]`. Too few: `ValueError: not enough values to unpack (expected at least C+X, got n)`. | yes |
| `FORMAT_VALUE` | A W, B R, C R, X FLG | X bits 0–1: conversion (`CONVERSION_NONE` 0, `STR` 1, `REPR` 2, `ASCII` 3) applied to `R[B]`; bit 2 `FORMAT_HAS_SPEC`: `R[C]` is the spec (an exact str), else C == B and the spec is `''`. `R[A] = format(converted, spec)`, which must return a str. An exact str with no conversion and no spec is returned as is. | yes |
| `BUILD_INTERPOLATION` | A W, B R_INTERP, C FLG | `R[A]` = `string.templatelib.Interpolation(R[B], R[B+1], conv, R[B+2])`: value, expression text (str), conversion C (0 none → `None`, 1 `'s'`, 2 `'r'`, 3 `'a'`), format spec str (`''` when absent). | no |
| `BUILD_TEMPLATE` | A W, B RB, C CNT, X K | `R[A]` = `Template` from the strings tuple `K[X]` (C+1 strs) and the C `Interpolation`s `R[B .. B+C]`, interleaved. | no |
| `COPY_RANGE` | A WB, B RB, C CNT | `R[A .. A+C] = R[B .. B+C]`, overlap-safe. | no |

#### 1.5.8 Imports, assertions, patterns

| Op | Operands | Semantics | Python? |
|---|---|---|---|
| `IMPORT_NAME` | A W, B R, C FLG, X N | `R[A] = __import__(name X, globals, locals, R[B], level)`: `R[B]` the fromlist (`None` or a tuple of str), C = `level << IMPORT_LEVEL_SHIFT \| mode` (`compiler::opflags`): mode `IMPORT_PLAIN` 0 (lazy only under PEP 810's global mode), `IMPORT_LAZY` 1 (`lazy import`/`lazy from`: a lazy import object, ADR 0041), `IMPORT_EAGER` 2 (never lazy: inside a function or class body, a `try` body, `except` clause or exceptional `finally` path, or `from … import *`); mode 3 is invalid. `locals` = the locals mapping (§1.1) in module/class code, `None` otherwise. Calls `builtins.__import__` when it was replaced, else the import system directly. Name X is `''` for `from . import x`. | yes |
| `IMPORT_FROM` | A RW_IMPORT, D N | Module = `R[A+1]`. `R[A] = getattr(module, name)`; on `AttributeError` try `sys.modules[f"{module.__name__}.{name}"]`; else `ImportError: cannot import name 'x' from 'm' (path)` (or `(unknown location)`). | yes |
| `IMPORT_STAR` | A R | `from R[A] import *` into the locals mapping (§1.1): names in `__all__`, else public names of `__dict__`. Only in module code. | yes |
| `ASSERT_FAIL` | A R, D FLG | Raise `AssertionError(R[A])`; D = `ASSERT_NO_MESSAGE` (1): raise `AssertionError()` and ignore A. `AssertionError` is the builtin class, not a name lookup. | message construction only |
| `MATCH_SEQUENCE` | A W, D R | `R[A]` = whether `type(R[D])` is a sequence for pattern matching (CPython's `Py_TPFLAGS_SEQUENCE`: list, tuple, range, memoryview, `collections.deque`, `array.array`, registered `Sequence` ABCs; never str, bytes, bytearray). | no |
| `MATCH_MAPPING` | A W, D R | Same with `Py_TPFLAGS_MAPPING` (dict, mappingproxy, registered `Mapping` ABCs). | no |
| `GET_LEN` | A W, D R | `R[A] = len(R[D])` (exact int). | yes |
| `MATCH_KEYS` | A W, B R, C R | Keys = the tuple `R[C]`; for each key `v = R[B].get(key, sentinel)` (the subject's `get` method, looked up once); any miss → `R[A] = None`; else `R[A]` = tuple of the values. A key equal to an earlier key: `ValueError: mapping pattern checks duplicate key ('k')`. | yes |
| `MATCH_CLASS` | A W, B R, C R, X K | Spec `K[X] = {positional n, keywords}`. `R[C]` not a type: `TypeError: called match pattern must be a class`. `R[B]` not an instance: `R[A] = None`. Positional: if n > 0, `__match_args__` of the class (must be a tuple of str: `TypeError: C.__match_args__ must be a tuple (got T)`; too short: `TypeError: C() accepts m positional sub-patterns (n given)` — `sub-pattern` singular for m = 1); the builtins `bool bytearray bytes dict float frozenset int list set str tuple` with no `__match_args__` accept one positional sub-pattern that matches the subject itself; a name given both positionally and as a keyword: `TypeError: C() got multiple sub-patterns for attribute 'a'`. Each attribute by `getattr`; `AttributeError` → `R[A] = None`. Success: `R[A]` = tuple of the n positional then the keyword values. | yes |

#### 1.5.9 Exceptions

| Op | Operands | Semantics |
|---|---|---|
| `RAISE` | A R, B R, C FLG | C = 0 (bare `raise`): re-raise `sys.exception()` unchanged (no traceback entry for this frame and no `__context__` change, §1.2), none: `RuntimeError: No active exception to reraise`. C has `RAISE_EXC` (1): `R[A]` is a class → instantiate with no arguments (must be a `BaseException` subclass), an instance → itself, else `TypeError: exceptions must derive from BaseException`. C also has `RAISE_CAUSE` (2): cause `R[B]`: `None` → `__cause__ = None`; a class → instantiated; an instance → itself; else `TypeError: exception causes must derive from BaseException`; sets `__suppress_context__ = True`. Then raise (§1.2). C = 2 alone is invalid. |
| `RERAISE` | A R, D FLG | Raise `R[A]` (an exception instance) again, with no new traceback entry and no `__context__` change. D = 0. |
| `EXC_ENTER` | A W, D R* | Handler entry. `R[A]` = the top handled-exception entry's value (`None` if none); the top entry becomes `R[D]`, the exception the unwinder stored in the region's `exc_dst`. *(D is read; the abi table's role for D was corrected from `W` to `R`, §1.10.)* |
| `EXC_LEAVE` | A R | The top handled-exception entry becomes `R[A]` (the value `EXC_ENTER` saved). |
| `EXC_MATCH` | A W, B R, C R | `R[A]` = whether exception `R[B]` is an instance of class `R[C]` or of any class in tuple `R[C]`. A non-`BaseException`-class in `R[C]`: `TypeError: catching classes that do not inherit from BaseException is not allowed`. |
| `EXC_GROUP_SPLIT` | A W_PAIR, B R, C R | `except*` (CPython `CHECK_EG_MATCH`). First validate `R[C]` like `EXC_MATCH`, and an `ExceptionGroup` subclass (or tuple containing one): `TypeError: catching ExceptionGroup with except* is not allowed. Use except instead.` Then: `R[B]` is `None` → `R[A] = R[A+1] = None`; `R[B]` itself an instance of `R[C]` (a non-group, or a group whose own class matches) → for a group, `R[A] = R[B]` unchanged (no `split` call, no new traceback entry), `R[A+1] = None`; for a non-group, `R[A]` = a new `BaseExceptionGroup('', [R[B]])` (an `ExceptionGroup` when possible) whose traceback gets one entry for this frame at the `except*` header (this instruction's location; the leaf keeps its own traceback), `R[A+1] = None`; not a group, no match → `R[A] = None`, `R[A+1] = R[B]`; any other group → `R[A], R[A+1] = R[B].split(R[C])` (a user-overridden `split` is called, even when every member matches; the parts get no extra traceback entry). Validation order: every member of a tuple `R[C]` is first checked to be a `BaseException` class (`catching classes that do not inherit…`), and only then are group classes rejected (oracle: `except* (ExceptionGroup, 1)` reports the former). A non-`None` match also becomes the top handled-exception entry (CPython: `sys.exception()` in an `except*` clause is the matched part; `EXC_LEAVE` restores the saved value). |
| `EXC_GROUP_MERGE` | A W, B R, C R | CPython's `_PyExc_PrepReraiseStar`: `R[B]` the original exception, `R[C]` an exact list of the exceptions raised or re-raised by the `except*` clauses plus the unmatched rest (`None` entries ignored). `R[A]` = the exception to raise, or `None`. |
| `WITH_ENTER` | A W_PAIR, D R | `mgr = R[D]`. Look up `__exit__` then `__enter__` on `type(mgr)` (special lookup, binding to `mgr`); missing: `TypeError: 'T' object does not support the context manager protocol (missed __exit__ method)` (or `__enter__`). Call `__enter__()`. `R[A]` = bound exit, `R[A+1]` = the enter result. |
| `WITH_EXIT` | A W, B R, C R | Call `R[B]` with `(None, None, None)` when `R[C]` is `None`, else `(type(e), e, e.__traceback__)` with `e = R[C]`. `R[A]` = the raw result (the compiler truth-tests it on the exception path). |
| `ASYNC_WITH_ENTER` | A W_PAIR, D R | As `WITH_ENTER` with `__aexit__` / `__aenter__` (messages say `asynchronous context manager protocol`), `R[A]` = bound `__aexit__`, `R[A+1]` = the **await iterator** of `__aenter__()`'s result (`GET_AWAITABLE` rules; non-awaitable: `TypeError: 'async with' received an object from __aenter__ that does not implement __await__: T`). |
| `ASYNC_WITH_EXIT` | A W, B R, C R | Call as `WITH_EXIT`; `R[A]` = the await iterator of the result (non-awaitable: `TypeError: 'async with' received an object from __aexit__ that does not implement __await__: T`). |

All of these may run Python except `EXC_ENTER`, `EXC_LEAVE`, `RERAISE`, `EXC_GROUP_SPLIT` of a non-group.

#### 1.5.10 Generators and coroutines

| Op | Operands | Semantics |
|---|---|---|
| `RESUME` | A W, D FLG | Only directly after the prologue of resumable code, D = `RESUME_START` (0). Runs only on the first resumption by `send`/`next`/`__next__`/`SEND`: `R[A]` = that resumption's value, always `None` (`send` rejects anything else before resuming: `TypeError: can't send non-None value to a just-started generator`). A `throw()`/`close()` into a fresh generator never reaches it: the exception is raised at pc 0, the generator's first instruction (§1.6). |
| `YIELD` | A R, B W, C FLG | Suspend, delivering `R[A]` to the resumer. On `send(v)` / `next()` (v = `None`): `R[B] = v`, continue with the next instruction (a narrow delegated `YIELD` continues at its `SEND`, pc − 2: the delegation loop below). C = `YIELD_VALUE` (0): a `yield` expression. C = `YIELD_DELEGATED` (1): a value passed through from the delegate in `R[A-1]`; then A == B and the instruction directly follows its `SEND` (shape below). In an async generator, a C = 0 yield is an `asend`/`__anext__` result (delivered as that awaitable's `StopIteration` value); a C = 1 yield passes through to the event loop. |
| `GET_AWAITABLE` | A W, D R | `R[A]` = the await iterator of `R[D]` (CPython `_PyCoro_GetAwaitableIter`): a coroutine → itself (already awaited: `RuntimeError: cannot reuse already awaited coroutine`); a generator with `CO_ITERABLE_COROUTINE` → itself; else `type(o).__await__(o)`, which must return an iterator that is not a coroutine (`TypeError: __await__() returned a coroutine` / `__await__() returned non-iterator of type 'T'`); no `__await__`: `TypeError: 'T' object can't be awaited`. |
| `SEND` | A W, B R, C R, X J | Delegation step, always in the shape below (B = A-1, C = A). Delegate `d = R[B]`, value `v = R[C]`. Exact generator or coroutine `d`: resume it with `v`; else `v is None` → `type(d).__next__(d)`, else `d.send(v)`. It yields `y`: `R[A] = y`, fall through. It returns `r` (finishes, or raises `StopIteration(r)`): `R[A] = r`, jump by X. Anything else raised propagates. `SEND` starts with the safepoint poll (D5): it is the delegation loop's only safepoint, since a narrow loop has no backward jump. |

The **delegation loop** (`await`, `yield from`, the awaits of `async with` and `async for`),
emitted only by `Compiler::delegate`:

```text
       (d = delegate, the await iterator or yield-from iterator; v = d + 1)
       LOAD_NONE  v
send:  SEND       v, d, v  -> done
       YIELD      v, v, YIELD_DELEGATED   resumes at `send` (pc(YIELD) - 2)
       [JMP       send]                    only when v > 255 (WIDE YIELD, resumes here)
done:  MOVE       d, v                     result
```

**Resume pc of a delegated YIELD.** A delegated `YIELD` without a `WIDE` prefix resumes (on
`send`/`next`, after `R[B] = v`) at pc(YIELD) − 2, its `SEND`, which is then never `WIDE`
either (its registers are v − 1 < v ≤ 255): one step of the loop is `SEND` + `YIELD`. A
`WIDE`-prefixed delegated `YIELD` (v > 255) resumes at the next instruction, which the
compiler makes `JMP send`. `throw`/`close` are unchanged (raise at the `YIELD`, or continue
at `done` = pc(YIELD) + the `SEND`'s X displacement read at pc(YIELD) − 1), and a suspended
image keeps `R[0 .. top(pc(YIELD)))`. A narrow loop has no backward jump, so its `SEND` is
not in `loops`; `SEND`'s own poll is the loop's safepoint. The live-top analysis and the
verifier add the implicit edge `YIELD → SEND` (writing v) for a narrow delegated `YIELD`.

### 1.6 Generator, coroutine and async-generator lifecycle (F8)

- **Call.** Calling a function whose code is resumable binds the arguments (same binder, same
  errors) into a fresh slot image of `framesize` slots: slot 0 = the new generator /
  coroutine / async-generator object, parameters from slot 1, the rest `UNBOUND`. The object
  stores the image, `pc = 0`, its own handled-exception entry (`None`), and state *created*. No
  instruction runs. `__name__`/`__qualname__` come from the function.
- **Resume** (`send`, `next`, `__next__`, `SEND`, `throw`, `close`, the async-generator
  protocol objects): copy the image onto the stack above `top`, push a `GEN` frame
  (`ret` = the resumer, `ret_dst` = where `SEND` or a native resume receives the value), push the
  generator's handled-exception entry, continue at the saved pc (pc 0 runs `ENTER`, the
  `MAKE_CELL`s and `RESUME` first; a `throw`/`close` into a fresh generator runs nothing,
  see Throw). A send value goes to the suspended `YIELD`'s B (or, on the first resumption,
  `RESUME`'s A, which is `None`). Re-entering a running Python generator raises
  `ValueError: generator already executing` (`coroutine already executing`,
  `anext(): asynchronous generator is already running`). Re-entering a running synchronous
  JavaScript generator with `next`, `throw` or `return` raises `TypeError: Generator is executing`
  without disturbing the active frame.
- **Yield.** `YIELD` copies `[0, top)` back into the image (`top` = its live top, §1.3.1;
  the image slots above it become `None`), saves pc = the next instruction (pc(YIELD) − 2,
  its `SEND`, for a narrow delegated `YIELD`, §1.5.10), pops the
  handled-exception entry and returns the value to the resumer.
- **Recursion depth.** `th.depth` counts the live frames, against `th.recursion_limit`
  (`sys.setrecursionlimit`). The frame **push** increments it and checks the limit before the
  frame exists: the call path's push, the Rust-to-Python entry push, and every generator
  resume (native and `SEND`, the first one included). Past the limit it raises the incoming
  frame's language's stack overflow (`RecursionError` for Python, `RangeError` for JS),
  at the call in the caller's context. Every frame pop decrements it:
  `RETURN`/`RETURN_NONE`, the unwinder popping a frame, `YIELD` suspending a `GEN` frame,
  generator completion, the `ENTRY` frame's pop. `ENTER` only checks stack space.
- **Return.** `RETURN`/`RETURN_NONE` in a `GEN` frame marks the object finished and delivers
  the value as CPython does (`StopIteration(value)` to `send`/`next`, the result of a `SEND`,
  `StopAsyncIteration` for an async generator's return). An exception leaving a `GEN` frame
  finishes it; a `StopIteration` becomes `RuntimeError: generator raised StopIteration`
  (`coroutine raised StopIteration`, `async generator raised StopIteration`), a
  `StopAsyncIteration` in an async generator becomes `RuntimeError: async generator raised
  StopAsyncIteration` (PEP 479).
- **Throw** into a fresh generator (never resumed, pc 0): push the frame and raise the
  exception at pc 0, the first instruction (`ENTER`), without running any instruction. No
  exception-table entry covers pc 0, so no handler in the body can catch it: the exception
  propagates to the thrower with a traceback entry for the definition's first line and the
  generator is finished (CPython: `g().throw(ValueError)` escapes a `try: yield … except
  ValueError` body; a later `next` raises `StopIteration`).
- **Throw** into a generator suspended at a `YIELD`:
  - C = 0: raise the exception at the `YIELD` PC, so the exception table decides.
  - C = 1 (delegating; the delegate is `R[A-1]`, `gi_yieldfrom`/`cr_await` report it). The
    caller's **raw** `throw` arguments (`typ[, val[, tb]]`) are forwarded unvalidated; they are
    validated and normalised only where the exception is finally injected into a frame.
    - The raw first argument is `GeneratorExit` (the class or an instance; this test is
      skipped on the async-generator `athrow`/`aclose` path): close the delegate (its
      `close()`, if any; an exact generator/coroutine delegate is closed directly); if closing
      raises, that error is raised at the `YIELD`; otherwise the raw arguments are validated
      and the resulting exception is raised at the `YIELD`.
    - Otherwise, a delegate that is an exact generator or coroutine receives the raw
      arguments recursively (the same throw algorithm on it); any other delegate with a
      `throw` attribute is called as `delegate.throw(*args)`. It yields `y` → the generator
      stays suspended at the same `YIELD` and `throw()` returns `y`; it returns `r` (or raises
      `StopIteration(r)`) → `R[A] = r` and continue at the delegation loop's `done`, whose PC
      is `pc(YIELD) + disp` where `disp` is the signed X word at `pc(YIELD) - 1` (the `SEND`'s
      jump, relative to the `YIELD`); it raises anything else → raise that at the `YIELD`.
    - No `throw` attribute: validate the raw arguments and raise the result at the `YIELD`.
- **Close**: throw `GeneratorExit`; the generator yielding a value in response:
  `RuntimeError: generator ignored GeneratorExit`. A fresh generator is closed by the fresh
  throw above: `GeneratorExit` escapes from pc 0, which `close()` treats as success, and the
  generator is finished.

### 1.7 Module and class bodies

- **Module runner** (`import`, `exec`, `eval`, `x2 FILE`): make a `Function` for the module code
  with the module's globals, then run it through `vm::call` with slot 0 = the locals mapping
  (the globals dict unless `exec`/`eval` gave another) and no arguments. `eval` returns the
  unit's result (an `eval`-mode unit returns its expression's value; the others return
  `None`); `exec` returns `None`.
- **Top-level-await module** (`COROUTINE` flag on module code, compiled with
  `PyCF_ALLOW_TOP_LEVEL_AWAIT`): running it creates a coroutine as calling an `async def`
  does (§1.6, nothing runs): image slot 0 = the coroutine, slot 1 = the locals mapping, the
  rest `UNBOUND`, `__name__`/`__qualname__` `<module>`. `eval(code)` returns that coroutine
  (awaiting it runs the body; its result is the expression's value for an `eval`-mode unit,
  else `None`); `exec(code)` returns `None` and drops the coroutine (CPython then warns
  `RuntimeWarning: coroutine '<module>' was never awaited`). Oracle: `eval(compile('await
  asyncio.sleep(0, result=5)', 'm', 'eval', flags=0x2000))` is a coroutine whose
  `asyncio.run` gives 5.
- **`__build_class__(func, name, *bases, **kwds)`** (builtins): CPython's algorithm (resolve
  `__mro_entries__`, metaclass, `__prepare__`), then run `func`'s code with slot 0 = the
  namespace and no arguments; it returns the `__class__` cell or `None`. After calling the
  metaclass, if the namespace had `__classcell__` that is a cell, the class is stored in it;
  CPython's `__classcell__` consistency errors apply.
- **`super()`** with no arguments: the calling frame's first parameter `R[param_base]` (the
  cell's contents if that slot is a cell) and the cell named `__class__` among the code's
  cells; missing → `RuntimeError: super(): __class__ cell not found` / `super(): no arguments`.

### 1.8 Flag operands (`compiler::opflags`)

| Opcode / field | Values |
|---|---|
| `LOAD_BOOL` D | 0, 1 |
| `MAKE_CELL` D | 0 empty, `MAKE_CELL_KEEP` 1; JavaScript lazy slots only: `MAKE_CELL_LAZY_EMPTY` 2 (reset to `UNBOUND`), `MAKE_CELL_LAZY_NEXT` 3 (detach from any old cell, keeping its contents) |
| `RESUME` D | `RESUME_START` 0 |
| `YIELD` C | `YIELD_VALUE` 0, `YIELD_DELEGATED` 1, `YIELD_JS_AWAIT` 2 (JS async function or async generator only, never a module's top-level `await`: await A in the driver; resume at the next instruction with the outcome in B, or throw at the suspension), `YIELD_JS_AWAIT_NEXT` 3 (likewise for a `for await` step: the driver calls `next()` on the async iterator A and awaits the result; a JS async generator's request settles straight into the driver, with no promise) |
| `RAISE` C | 0, `RAISE_EXC` 1, `RAISE_EXC|RAISE_CAUSE` 3; JavaScript only: `RAISE_EXC|RAISE_JS` 5 (pass exception instances through; wrap other values without coercion) |
| `RERAISE` D | 0 |
| `ASSERT_FAIL` D | 0, `ASSERT_NO_MESSAGE` 1 |
| `LOAD_COMMON_CONST` D | 0–4 (`CommonConst`) |
| `BR_CMP_*` C | a valid `CmpFlags` byte |
| `FORMAT_VALUE` X | conversion 0–3 in bits 0–1, `FORMAT_HAS_SPEC` 4; nothing else |
| `BUILD_INTERPOLATION` C | conversion 0–3 |

### 1.9 Intrinsics (`Constant::Intrinsic`)

Objects the runtime supplies through `LOAD_CONST`, so the compiler needs no shadowable name.
The functions are native callables invoked with an ordinary `CALL`; their names never appear
in tracebacks of correct programs.

| `Intrinsic` | Object |
|---|---|
| `StopAsyncIteration` | the builtin class (the `async for` exit handler matches it) |
| `PrintExpr` | `f(value)`: interactive display: call `sys.displayhook(value)`; `RuntimeError: lost sys.displayhook` when missing |
| `TypeVar` | `f(name)` → `typing.TypeVar(name)` with `infer_variance=True` (PEP 695) |
| `TypeVarWithBound` | `f(name, evaluate_bound)` → a TypeVar whose `__bound__` is computed lazily by calling `evaluate_bound` (CPython `INTRINSIC_TYPEVAR_WITH_BOUND`) |
| `TypeVarWithConstraints` | `f(name, evaluate_constraints)` → lazily computed `__constraints__` |
| `ParamSpec`, `TypeVarTuple` | `f(name)` |
| `SetTypeParamDefault` | `f(type_param, evaluate_default)` → sets the lazy `__default__`, returns `type_param` |
| `SubscriptGeneric` | `f(type_params)` → `typing.Generic[*type_params]` |
| `TypeAlias` | `f(name, type_params_or_None, evaluate_value)` → `typing.TypeAliasType` with a lazy `__value__` |
| `JsRegExpLiteral` | `f((source, flags))` → a fresh RegExp with `lastIndex = 0`; the immutable pool tuple keys the realm’s weak cache of compiled payloads. Never reads the `RegExp` binding. |

### 1.10 Where this contract resolves or changes the abi table

| Item | Resolution |
|---|---|
| `ITER_NEXT` | Bottom-of-loop back edge: jumps to the body when it has an item, falls through when exhausted (as in abi.md and `opcodes.rs`). |
| `AITER_NEXT` | The abi row says it *awaits* `anext()`. One instruction cannot await: a frame suspends only at `YIELD` (F8). It therefore produces the await iterator and jumps only on a synchronous `StopAsyncIteration`; the awaiting is the delegation loop. Encoding and roles unchanged; the row's text must change. |
| `ASYNC_WITH_ENTER` / `ASYNC_WITH_EXIT` | "awaitable" means the await iterator (so the `'async with'` messages come from these opcodes, not `GET_AWAITABLE`). Text change only. |
| `EXC_ENTER` | D is read, not written: the unwinder stores the exception in the region's `exc_dst` and `EXC_ENTER` reads it. Role of D: `W` → `R` (no encoding change; the abi table now has `AD(W, R)`). |
| `SEND`, `YIELD` C=1 | `SEND` keeps the abi table's meaning. The compiler only emits it in the fixed delegation shape (§1.5.10), which lets the vm find the delegate (`R[A-1]`) and the loop exit for `throw`. No encoding change. |
| `DICT_MERGE` | Callee for messages at `R[A-3]` (shape §2.2.10). |
| `GET_ITER` for `yield from` | Distinguished by the iterator site's `IterSite::YieldFrom` instead of a flag. |

---

## Part 2 — Lowering

### 2.0 Conventions

Examples use the disassembly format of Part 3 (P6) without headers and with one PC column:
`rN` registers, `N'x'` names, `U0 x` cells, `@x` attribute/global sites, `C0` call sites,
`T0` iterator sites, `-> pc` jump targets, `#n` counts, flags by name. Constants are annotated
inline (`K3=…`, abbreviated) where the dump prints `K3` and lists the value under `consts:`.
Exception table entries are `[start, end) → target exc rN`; `loops:` lists loop headers.
Register numbers and PCs follow the core's allocator and are what the core produces for these
exact sources, but tests check **shapes** (opcode sequence, operand roles, table
structure) and behaviour, not register numbers.

Everything is emitted through the core (`crates/compiler/src/{desc,names,call,closure,driver}.rs`):
expression descriptors (`ExprDesc`), `pin`, `materialize_reg`, `materialize_any_reg`, `discard`, `binary`,
`inplace`, `unary`, `compare`, `branch_compare`, `branch_truth`, `begin_join`/`join_if`/
`join_exit`/`end_join`, `load_name`/`store_name`/`delete_name`, `load_attr`/`store_attr`/
`delete_attr`, `get_item`/`store_item`/`delete_item`, `open_call`/`call_arg`/`load_method`/
`finish_call`/`finish_call_ex`, `get_iter`/`iter_in`/`begin_for`/`end_for`/`aiter_next`,
`delegate`, `begin_function`/`function_input`/`finish_function`, `nested_unit`,
`push_handler`/`pop_handler`, `push_block`/`pop_block`/`leave_blocks`,
`push_inlined`/`pop_inlined`/`save_slot`/`reload_slot`/`restore_slot`,
`set_location`/`restore_location`, `is_reachable`, `pack_positional`, `fail`. `BlockKind` is
`Loop{continue_to, break_to}`, `Finally{body}`, `With{exit, asynchronous, location}`,
`Handler{saved, name}`. The rules they enforce (pin before compiling what
follows; a `Reloc` is placed before anything else is emitted; temporaries are LIFO; call
windows hold nothing else) are part of this contract.

**Dead code.** Lowering always runs for every statement and expression, reachable or not,
so every compile-time diagnostic fires exactly as in CPython (which reports `'break' outside
loop`, starred-assignment errors, invalid patterns, `'yield' outside function` in a dead
class body, `'return' with value in async generator` in a dead nested function, … in code
after a `return`, and in `if 0:` bodies). The emitter drops every instruction emitted while
control cannot reach it (handle `InsId::DEAD`; placing its destination is a no-op). Control
becomes unreachable after an unconditional `JMP`, `RETURN`, `RETURN_NONE`, `RAISE`, `RERAISE`
or `ASSERT_FAIL`, and reachable again only when a label with a live incoming edge is bound:
a live jump, a live exception region's handler, or a loop label created while reachable. A
label bound in dead code with no live incoming edge leaves the emitter unreachable. Dropped
jumps add no edges, dropped back edges make no loop header, dropped instructions get no
exception-table or position entries, and a `def`/`class`/`lambda` in dead code is compiled
(its diagnostics fire) but `finish_function` adds no constant for it. Registers, labels,
blocks and regions are allocated and balanced as usual. The unit always ends in a terminator:
`nested_unit` appends `RETURN_NONE` only when the end is reachable, and otherwise the last
emitted instruction is the terminator that made it unreachable.

Consequences for P1–P4: never test `is_reachable()` to skip lowering; emit trailing `JMP`s
and `RETURN`s unconditionally (dropped when dead). `while False: body else: e` lowers the body
(inside its `Loop` block) after the entry `JMP`, so only `e` is emitted; `while True: body
else: e` lowers `e` after the back-edge `JMP`, so it is not emitted.

**Line markers.** CPython keeps a `NOP` for a statement that would otherwise leave its line
without an instruction, so `sys.settrace`/`sys.monitoring` line events, `bdb`/`pdb`
stepping, `trace` counts and coverage see that line. The same statements begin with a
line-marker `NOP` at their span (`Emitter::line_nop`): `pass`, a constant expression
statement (`...`, a string or number that is not the unit's docstring; displayed values in
`single` mode are not constant statements), `try:` (all forms), and an `if`/`elif` or `while`
whose test is a literal (the test folds away). Nothing else gets one (`global`, `nonlocal`,
an annotation without value, `else:`/`finally:` lines get none, as in CPython). The
docstring statement of a module or class, and of a function unless at `-OO`, is not lowered
at all (`stmt::unit_body`): a docstring-only function's implicit `return None` carries the
`def` line, as in CPython. In `finish`, before and after jump optimisation, a marker is
dropped when it marks no line of its own (CPython's `basicblock_remove_redundant_nops`): when
it has no position, when the instruction before it falls through into it (no jump or handler
enters the marker) and is on its line, or when the instruction after it is on its line.
`while True:` emits its marker before the loop (once per entry) and gives the back-edge
`JMP` the `while` line, so each iteration reports the line without an extra instruction.
A name expression statement (`self`) begins with a marker too: a bound local loads nothing.
A `break`, `continue` or `return` that leaves a non-loop block emits its marker before the
cleanups (CPython's `NOP` before `compiler_unwind_fblock_stack`), so its line is reported
before a `finally` body or `__exit__` runs; after a `finally` or `with` cleanup its `JMP` or
return has no position (CPython's `*ploc = NO_LOCATION`).

**Emission scratch.** `ScratchStack` lends a boxed emitter to each active unit and reuses
it after the unit finishes. Units in the same compilation share one finish workspace.
A completed `CodeUnit` owns its output tables; no reference to scratch escapes.

**Constant folding** (2.2.1) and **jump optimisation**, which the emitter applies to every
unit in `finish` before layout, in this order:
- a conditional branch (`BR_TRUE`, `BR_FALSE`, `BR_CMP_VV/VK`) whose target is the
  instruction right after an unconditional `JMP` that follows it, where no jump or exception
  handler enters that `JMP`, becomes the inverted branch to the `JMP`'s target and the `JMP`
  goes, when the `JMP` has no position or is on the branch's line (`if x: break` on one line
  → one `BR_TRUE x -> end`; a `break` on its own line keeps its `JMP` and line, as CPython);
- a `JMP` to the next instruction becomes a line marker with its position (`while False:`'s
  entry jump, a `case` body's jump to the end when the end is next, a trailing `break` or
  `continue`, the jump of `if 0:`), which the marker rule above then drops unless it is the
  only instruction of its line (CPython keeps such a jump's line the same way);
- a `JMP` or conditional branch to an unconditional `JMP` goes to that jump's final target
  (chains followed; a hop that would make the jump backwards is taken only into a loop
  header; only over `JMP`s without a position or on the jumping instruction's line, as
  CPython's `jump_thread`). The price, measured on the 20 kernels (Nov 18, interpreter):
  18 keep byte-identical bytecode; `fannkuch` runs one more `JMP` per `break` of
  `if c:\n break` (the non-breaking path is unchanged); `exceptions_hot` runs one more `JMP`
  per iteration of a `while True:` whose `try` body ends the iteration, because the back
  edge carries the `while` line CPython reports each iteration (1.2 M `JMP`s, under 0.1%).
Only `JMP`s and markers are removed (or `JMP`s turned into markers) and none can raise, so
the positions and exception-table entries of every instruction that can raise are unchanged;
loop headers are recomputed from the remaining backward jumps.

**Locations.** Every statement sets the location to its span before emitting; every
expression that can raise sets it to its own span before its raising instruction and
restores the enclosing one afterwards (CPython attributes a failing `a.b` to the `a.b`
span). Prologue instructions carry the unit's first line; implicit `return None` carries the
last statement's location (the first line when the body is only a docstring).
Generated code has no position (`Location::NONE`, CPython's `NO_LOCATION`): a handler's
`EXC_ENTER` and its cleanups (`EXC_LEAVE`/`RERAISE`, the `as` name's unbinding, the `except*`
merge), the no-match `RERAISE`, the `JMP` after a `try` or `with` block, an `async for`
back edge, a class body's trailer. After jump optimisation `finish` gives such an
instruction its single predecessor's position (CPython's `propagate_line_numbers`): the
instruction before it when that one falls through and no jump enters it, else the one jump
entering it when nothing falls through; a handler target (exceptions are no predecessors)
and an instruction several paths reach keep none. A local's store from a value whose last
instruction is on another line is a `MOVE` on the store's line (a decorated definition binds
on its `def`/`class` line, as CPython's `STORE_FAST`).

### 2.1 Units and scope entry

`Compiler::nested_unit(key, body)` opens a unit for a symbol-table scope and emits:

```text
ENTER
MAKE_CELL rS, KEEP|0      for each slot cell of a function-like scope (KEEP for parameters),
                          and each hidden class cell (0)
RESUME rT, START          resumable code only (rT a scratch temporary)
… body …
RETURN_NONE               if the end is reachable
```

**Docstrings.** A module, class or function docstring (a str literal as the body's first
statement) is stored **cleaned**, as CPython 3.13+ does at compile time (`_PyCompile_CleanDoc`),
by `definition::doc_constant(cx, ConstId) -> ConstIdx`: expand tabs to 8 columns; remove the
first line's leading spaces; compute the margin = the smallest number of leading spaces of the
later lines that contain anything but spaces; remove up to that many leading spaces from every
later line. Nothing else changes (no trailing-space stripping, no blank-line removal). Oracle:
`"""mod\n   doc\n\t  more\n"""` gives `__doc__ == 'mod\ndoc\n       more\n'`. The module and
class store it with `STORE_NAME __doc__`; a function records it with `set_docstring`.
Both code generators use the same cleaner. Tab-free docstrings retain their generalized
UTF-8 encoding throughout: the cleaner copies byte spans instead of re-encoding code points.

**Modes.** The caller parses with the matching `frontend::parse::parse` mode and builds the
symbol table; the module unit's shape follows the root:
- `exec` (`Mode::Module` → `Mod::Module`): `definition::annotations_prelude(cx,
  ScopeKey::ModuleAnnotations, body)`, then the cleaned docstring to `__doc__`
  (`STORE_NAME`), then `stmt::body`; `RETURN_NONE`.
- `eval` (`Mode::Expression` → `Mod::Expression`): `RETURN` of the expression.
- `single` (`Mode::Interactive` → `Mod::Interactive`): no docstring (a leading string is
  displayed), the annotations prelude as in `exec` (oracle: `x: int = 1` leaves
  `__annotate__` in the namespace), then the statements, each module-level expression
  statement displayed through `Intrinsic::PrintExpr` (2.3.1); `RETURN_NONE`.
- `func_type` (`Mod::FunctionType`): `function type signatures can only be parsed, not
  compiled`.

**Options** (`compiler::Options`, `compile_with_options`; `compile` uses the default):
- `optimize` (`compile(optimize=)`, `-O`; the caller resolves `-1` to the interpreter's
  level): `__debug__` loads are the constant `optimize == 0` (`Compiler::load_name`, so
  `if __debug__:` / `while __debug__:` fold through the constant branch and dead-code
  dropping); level ≥ 1 removes `assert` statements entirely (nothing lowered, as CPython's
  `codegen_assert`); level 2 also drops docstrings (`Compiler::docstring` returns `None`: no
  module or class `__doc__` store, function `docstring` `None`, no `HAS_DOCSTRING` flag;
  oracle: `f.__doc__`, `C.__doc__` are `None` and the module namespace has no `__doc__`).
- `future_annotations`: `CO_FUTURE_ANNOTATIONS` inherited from the caller (unless
  `dont_inherit`), OR-ed with the module's own `from __future__ import annotations`; the
  symbol table must be built with the same effective flag.
- `top_level_await` (`PyCF_ALLOW_TOP_LEVEL_AWAIT`, 0x2000): the symbol table, built with the
  flag, accepts `await`, `async for`, `async with` and asynchronous comprehensions directly in
  the module scope (not in class bodies, lambdas or plain functions) and marks the module
  scope `COROUTINE`; the core then gives the module unit `COROUTINE` (only with this option,
  CPython's `compute_code_flags`), a `RESUME`, and reserved slots `.generator`, `.locals`
  (§1.1). Oracle: `exec`, `eval` and `single` units that await all get `CO_COROUTINE`; a
  module-level async generator expression alone does not make the module a coroutine.

Frame layout and `co_*` fields (name, qualname per CPython's `compiler_set_qualname`, flags
per `compute_code_flags`, arg counts, first line = first decorator's line for decorated
definitions) are computed by the core.

```python
def g(x):
    def h(): return x
    yield h
```

```text
g:  slots r0 .generator, r1 x (cell U0), r2 h      flags GENERATOR
0  ENTER
1  MAKE_CELL r1, KEEP
2  RESUME r3, START
3  CELL_REF r3, U0 x                         MAKE_FUNCTION window r3..r4
4  MAKE_FUNCTION r2, K0=<code h>, K1=spec{base r3, cells 1}
5  YIELD r2, r3, VALUE                       sent value discarded into r3
6  RETURN_NONE
h:  cells U0 x (closure 0)
0  ENTER
1  LOAD_CELL r0, U0 x
2  RETURN r0
```

### 2.2 Expressions

#### 2.2.1 Names and literals

| Resolution (core `resolve`) | Load | Store | Delete |
|---|---|---|---|
| fast local, proven bound | read in place (`Slot`) | the value's last instruction writes the slot | `DELETE_LOCAL` |
| fast local, not proven | `LOAD_LOCAL t, rS` | same | `DELETE_LOCAL` |
| cell / free | `LOAD_CELL` | `STORE_CELL` | `DELETE_CELL` |
| free in a class body | `LOAD_LOCALS m` + `LOAD_FROM_DICT_OR_DEREF t, m, U +N` | `STORE_CELL` | `DELETE_CELL` |
| global (function-like scope) | `LOAD_GLOBAL` | `STORE_GLOBAL` | `DELETE_GLOBAL` |
| implicit global in a scope that can see a class | `LOAD_CELL m, __classdict__` + `LOAD_FROM_DICT_OR_GLOBALS` | – | – |
| free in such a scope | `LOAD_CELL m, __classdict__` + `LOAD_FROM_DICT_OR_DEREF` | `STORE_CELL` | `DELETE_CELL` |
| module/class name | `LOAD_NAME` (class body inside an inlined comprehension: `LOAD_GLOBAL`) | `STORE_NAME` | `DELETE_NAME` |

Private names are mangled (`__x` in class `C` → `_C__x`) for names, attributes and the
qualname lookup; keyword-argument names are not mangled.

Literals: `None`, `True`, `False` → `LOAD_NONE`, `LOAD_BOOL`; ints in `[-32768, 32767]` →
`LOAD_SMALLINT`; everything else → `LOAD_CONST`. As operands they stay unloaded (`VK`/`KV`
forms, `BR_CMP_VK`, `GET_ITEM_K`). **Folding**, as CPython 3.14's optimizer folds and never
moving an error to compile time: unary `-`/`+` of an int, float or complex literal and `~` of
an int literal (`~1.0` stays a runtime `INVERT`, which raises `TypeError`); a tuple display of
literals (recursively) → one `Tuple` constant; a list or set display of literals that is the
**last** comparator of a comparison whose operator before it is `in`/`not in` → `Tuple` /
`FrozenSet` constant (`x in [1, 2]` folds; `x in [1, 2] == y` keeps the list, because there
it is also the left operand of `==`). In the core (`desc.rs`, `folding.rs`), a binary
operation whose operands are both constants (literals or folded results; not `bool`) folds
when its result is exact and it cannot raise: int `+ - * // % ** << >> & | ^` within `i64`
(Python floor division and modulo; `**` only with a non-negative exponent; shifts by a
non-negative count), int or float `+ - *` and `/` by a non-zero divisor on floats and ints
up to 2**53 (exact conversion), `str + str`, `bytes + bytes`, `tuple + tuple`, and `str`,
`bytes` × int up to 4096 code points or bytes, `tuple` × int up to 256 items (CPython's
`MAX_STR_SIZE`/`MAX_COLLECTION_SIZE`). `not` of a constant folds to its truth; `-`, `+` of an
int or float constant and `~` of an int constant fold. Everything else runs (`2 ** 100`,
`1 / 0`, `"%s" % x`, float `//`, `%`, `**`). Oracle: `"ab" + "cd"` → `'abcd'`, `2 ** 10` →
`1024`, `"a" * 3` → `'aaa'`, `(1, 2) + (3,)` → `(1, 2, 3)`, `not True` → `False`.

#### 2.2.2 Arithmetic and unary operators

Left operand pinned before the right is compiled; then `binary`: right literal → `opVK`, left
literal → `opKV` (binary only), else `opVV`. `x ** y` is `POW`; three-argument `pow` is a call.

```python
def f(a, b): return a.x + b * 2
```
```text
0  ENTER
1  LOAD_ATTR r2, r0, @x
2  MULVK r3, r1, K0=2
3  ADDVV r2, r2, r3
4  RETURN r2
```

`1 - a` → `SUBKV t, rA, K=1`. `-a` → `NEG`; `not a` → `NOT`; `+a` → `POS`; `~a` → `INVERT`.

#### 2.2.3 Comparisons

Value context keeps the rich result: `a < b` → `CMP_LT`; `1 < x` → `CMP_K dst, rX, K=1, LT|KLeft`.
Condition context fuses: `if a < b:` → `BR_CMP_VV rA, rB, LT|IfFalse → else`. A literal on
either side uses `BR_CMP_VK`: `x is None` → `BR_CMP_VK rX, K=None, IS|…`. `KLeft` puts the
literal first without reflecting the operator; `not (a < b)` inverts only the branch sense.

Chained comparisons evaluate each middle operand once, retaining its value across the first
comparison and truth test: either may rebind a local through `frame.f_locals`. The chain stops
at the first false link. Value context uses a join:

```python
def f(a, b, c): return a < b < c
```
```text
0  ENTER
1  MOVE r4, r1
2  CMP_LT r3, r0, r4
3  BR_FALSE r3 -> 5
4  CMP_LT r3, r4, r2
5  RETURN r3
```

Condition context: each link branches to `else` when false.

For a terminal `in` or `not in` with a list or tuple display of one to eight unstarred
items, a nonconstant display needs no container. The needle and all items are staged in
evaluation order before the first comparison. For each item, `BR_CMP_* IS` checks identity
before `BR_CMP_* EQ` truth-tests `item == needle`, with the item on the left. The first
match ends the search. In condition context the chain jumps directly; in value context it
selects `True` or `False`. `not in` reverses the outcomes. Constant displays still fold,
and a display used as a middle operand must retain its value for the next comparison.

The code unit records each lowered test in its `membership` table: the PCs `[start, end)`
from the chain's first compare-and-branch to the end of the chain (condition) or of the
result's loads (value), the item count, `in` or `not in`, and for a condition the
`POP_JUMP_IF_TRUE`/`FALSE` sense and target CPython would compile after `CONTAINS_OP`. The
emitter remaps the region through jump optimisation and exit copies and reads the
condition's sense and target from the chain's last branch after them. Only `dis` reads the
table ([ADR 0230](../adr/0230-dis-presents-lowered-membership.md)).

#### 2.2.4 Boolean operators and conditional expressions

Never materialise a bool; the result is an operand. Value context (`begin_join`):
`a or b` → each operand but the last `join_if(…, IfTrue)`, the last `end_join`; `and` uses
`IfFalse`.

```python
def f(a, b): return a or b
```
```text
0  ENTER
1  MOVE r2, r0
2  BR_TRUE r2 -> 4
3  MOVE r2, r1
4  RETURN r2
```

Condition context: `a and b` → `branch(a, IfFalse, else)`, `branch(b, IfFalse, else)`;
`a or b` → `branch(a, IfTrue, then)`, `branch(b, IfFalse, else)`, `then:`; `not e` flips
the sense; a literal's truth emits a `JMP` or nothing.

`x if c else y` → join: `branch(c, IfFalse, L)`, `join_exit(x)`, `L:`, `end_join(y)`.

#### 2.2.5 Attributes, subscripts, slices

`a.b` → `LOAD_ATTR`. `a[i]` → `GET_ITEM t, rA, rI +I`; literal key → `GET_ITEM_K`.
`a[i, j]` subscripts with the tuple. `a[lo:hi]` / `a[lo:hi:st]`: missing bounds are `None`;
the bounds go into a window and `BUILD_SLICE s, w, #2|#3`, then `GET_ITEM`.

```python
def f(a, n): return a[1:n]
```
```text
0  ENTER
1  LOAD_SMALLINT r2, 1
2  MOVE r3, r1
3  BUILD_SLICE r2, r2, #2
4  GET_ITEM r2, r0, r2 +I0
6  RETURN r2
```

#### 2.2.6 Calls

Open the window, put the callee in `B-2`, then the arguments in source order, then finish.

| Call shape | Lowering |
|---|---|
| `f(a, b)` | args `B, B+1`; `CALL dst, B, #2` |
| `f(a, k=1)` | positional then keyword values; `CALL_KW dst, B, #2`, site kwnames `('k',)` |
| `o.m(a)` (attribute callee, no keywords, no `*`/`**`) | reserve `B` (`call_arg`); a receiver that is a bound local (or other `Slot`) is read in place, `LOAD_METHOD B-2, rO, @m` (no copy: the instruction stores the receiver or `NoSelf` into `B`), anything else is materialised into `B` first, `LOAD_METHOD B-2, B, @m`; args from `B+1`; `CALL_METHOD dst, B, #1` |
| `o.m(a, k=1)` | same method lookup as `o.m(a)`; stage the positional then keyword values from `B+1`, then `CALL_METHOD dst, B, #2` with site kwnames `('k',)` |
| `super().m(a)`, `super(C, o).m(a)` (CPython's `can_optimize_super_call`) | reserve `B`; stage `super` (its normal name load), then `__class__` (cell load) and the unit's first parameter at the `super()` call's location, or `C` and `o`, in three new temporaries `T..T+2`, released; `LOAD_SUPER_METHOD B-2, T, @m + X` at the attribute's location; args from `B+1`; `CALL_METHOD`. Applies when the callee `super` resolves as an implicit global (no local, cell, `global` or inlined-comprehension binding) and the module scope never mentions `super`, neither call unpacks arguments, the attribute is not `__class__`, and either two unstarred arguments, or none in a unit with a positional parameter (`co_argcount > 0`) that sees `__class__` as a free variable. `super(…).attr` as a value: the same staging and `LOAD_SUPER_ATTR dst, T, @attr + X`; keywords on the method call use the same `CALL_METHOD` keyword site as other method calls. |
| any `*` or `**` | `CALL_EX` with packs `B` (positional) and `B+1` (keywords): see below |

`CALL_EX` packs. Positional: a single `*x` and nothing else → `x` itself (so `CALL_EX`'s
conversion raises the `f() argument after *` message); otherwise an exact list: leading plain
arguments with `BUILD_LIST`, each `*x` with `LIST_EXTEND`, each later plain argument with
`LIST_APPEND`. Keywords: no keywords → `LOAD_NONE B+1`; otherwise build the leading
`name=value` run in `B+1` (`BUILD_DICT_SHAPE` for a nonempty compact run, `BUILD_DICT`
otherwise). Merge each `**m` and each subsequent named run with `DICT_MERGE`. All values
in a run are evaluated in source order, before the merge can raise for a duplicate key.

```python
def f(g, a, x, m): return g(1, *a, x, k=2, **m)
```
```text
0  ENTER
1  MOVE r6, r0                       window r4..r7, B = r8
2  LOAD_SMALLINT r8, 1
3  BUILD_LIST r8, r8, #1
4  LIST_EXTEND r8, r1
5  LIST_APPEND r8, r2
6  LOAD_SMALLINT r10, 2
7  BUILD_DICT_SHAPE r9, r10, #1 +X K1=dict_shape('k')
9  DICT_MERGE r9, r3
10 CALL_EX r4, r8, r8 +C0
12 RETURN r4
```

Decorators and other call chains nest windows: a window may be opened above an argument
slot of an outer window that is reserved but not yet written (2.4.1).

Arguments staged before a `*`/`**` turns the call into `CALL_EX` (a class header: the body
function and the name are staged before the bases are seen) are packed with
`Compiler::pack_positional(&mut CallWindow)`: it emits `BUILD_LIST B, B, #n` over the `n`
staged arguments (or reserves `B` and emits `#0` when `n` is 0), and the window then holds
one argument, the list in `B`. The call continues with `LIST_EXTEND B, …`/`LIST_APPEND B, …`,
`call_arg` for the keyword pack in `B+1`, and `finish_call_ex`. It is not allowed on a method
window or with temporaries live in the window (the core asserts both).

#### 2.2.7 Lambdas

`definition::lambda` compiles the `Lambda` scope (body: `RETURN` of the expression) and
returns `finish_function`'s descriptor; defaults and keyword defaults as in 2.4.1; no
annotations.

#### 2.2.8 Comprehensions

For `len([expr for x in iterable if x & mask])` with one constant set bit, the compiler
can attempt a count without building the list. It evaluates and saves the callable before
the iterable. The shortcut requires builtin `len`, an exact range, a private loop target,
and proof that the element uses only total immediate-integer operations. The runtime counts
set bits in the progression using its period. An unsupported stride, an active trace/profile
or allocation observer, a pending poll, or another failed guard takes the ordinary comprehension
and call with the already evaluated inputs. No user expression is repeated on fallback.

**Inlined** (`list`/`set`/`dict` comprehensions whose scope has `COMP_INLINED`, PEP 709),
inside the current unit:

1. Allocate the result register and build the empty result (`BUILD_LIST r, r, #0`,
   `BUILD_SET`, `BUILD_DICT`). Creating it first is unobservable and keeps LIFO order.
2. Evaluate the first iterable in the enclosing scope; `GET_ITER` (`IterSite::For`) or
   `GET_AITER` for `async for`.
3. `push_inlined(scope)`; for every `Local`/`Cell` symbol of the comprehension scope except
   `.0`: `save_slot` its frame slot, `CLEAR` it; a `Cell` symbol also gets
   `MAKE_CELL rS, 0` (a fresh cell per evaluation). Exception: a `Cell` symbol whose name is a
   free variable of the enclosing unit has no slot; it *is* that closure cell (CPython reuses
   the free variable's cell: in `def inner(): r = [lambda: x for x in range(2)]; return x`
   with `x` free, the comprehension rebinds the outer `x`), so it is neither saved, cleared
   nor given a fresh cell.
4. Open an exception region over the loops (exc register allocated before it).
5. Loops (2.3.12 shape for each `for`, `ifs` as `branch(…, IfFalse, next)`), innermost body
   `LIST_APPEND` / `SET_ADD` / `DICT_SET` (key then value evaluated, PEP 572 order). Fast
   path (CPython's, inlined and non-inlined alike): a `for y in [e]` or `for y in (e,)` clause
   other than the first, whose single element is not starred, does not loop: it evaluates `e`
   and binds it to `y` (the target store), then continues with the next clause.
   PEP 798 elements: a starred `*v` element evaluates `v` and adds its items with
   `LIST_EXTEND` / `SET_UPDATE` (their messages are CPython's for comprehensions too); a dict
   comprehension without a value (`{**m for …}`) evaluates `m` and emits `DICT_UPDATE`. The
   location is the element (the `*v` / `m` span).
6. Close the region; `restore_slot` each saved slot (reverse order); `pop_inlined`;
   `JMP` over the handler; handler: `reload_slot` each, `RERAISE exc`.

```python
def f(a): return [x * 2 for x in a if x]
```
```text
0  ENTER
1  BUILD_LIST r2, r2, #0
2  GET_ITER r3, r0 +T0
4  MOVE r4, r1                   save x
5  CLEAR r1, #1
6  JMP -> 10
7  BR_FALSE r1 -> 10              body: x arrives in r1
8  MULVK r6, r1, K0=2
9  LIST_APPEND r2, r6
10 ITER_NEXT r1, r3, T0 -> 7
12 MOVE r1, r4                   restore x
13 JMP -> 16
14 MOVE r1, r4                   handler
15 RERAISE r5, 0
16 RETURN r2
exceptions: [6, 12) -> 14 exc r5
loops: 7
```

**Not inlined** (generator expressions; comprehensions the symbol table did not inline):
a nested unit whose only parameter `.0` is the first iterator. The caller evaluates the first
iterable, `GET_ITER`s it into the argument slot and calls the new function with one argument.
A generator expression's unit is a generator: its body yields each element with
`YIELD v, scratch, VALUE` and returns `None`; a non-inlined list/set/dict comprehension
builds the result and returns it. Inside, the first loop iterates `.0` with
`iter_in(slot of .0, For)` (no `GET_ITER`). A generator expression's `GET_ITER` of the first
iterable is located at the whole expression (CPython 3.15 takes the iterator in the new frame
before it starts, so the failure is reported at the call). A starred element `*v` of a
generator expression is a plain inner loop, not `yield from`: `GET_ITER t, v` at the element,
then `ITER_NEXT` items each yielded with `YIELD item, scratch, VALUE` (sent values discarded).

```python
def f(a): return (x for x in a)
```
```text
f:
0  ENTER
1  MAKE_FUNCTION r3, K0=<code genexpr>, K1=spec{base r5, cells 0}
2  GET_ITER r5, r0 +T0
4  CALL r1, r5, #1 +C0
6  RETURN r1
<genexpr>:  slots r0 .generator, r1 .0, r2 x   flags GENERATOR|NESTED|…
0  ENTER
1  RESUME r3, START
2  JMP -> 4
3  YIELD r2, r3, VALUE
4  ITER_NEXT r2, r1, T0 -> 3
6  RETURN_NONE
loops: 3
```

Async comprehensions use `GET_AITER` and the `async for` shape (2.3.13) and make an inlined
comprehension's unit a coroutine as CPython does.

#### 2.2.9 f-strings and t-strings

f-string: each piece into consecutive registers of a window — a `str` literal with
`LOAD_CONST`, a replacement field with `FORMAT_VALUE` — then `BUILD_STR dst, w, #n`. One piece
only: no `BUILD_STR`. A field evaluates its expression, then its spec (itself an f-string
built into a register), then formats. Debug text (`{x=}`) is already a literal piece in the
AST, and its default conversion is `!r` there.

```python
def f(x, w): return f"a{x!r:>{w}}b"
```
```text
0  ENTER
1  LOAD_CONST r2, K0='a'
2  LOAD_CONST r4, K1='>'
3  FORMAT_VALUE r5, r1, r1 +X NONE
5  BUILD_STR r4, r4, #2
6  FORMAT_VALUE r3, r0, r4 +X REPR|HAS_SPEC
8  LOAD_CONST r4, K2='b'
9  BUILD_STR r2, r2, #3
10 RETURN r2
```

t-string: the static strings become one `Template` constant (interpolations + 1 strs, empty
strs between adjacent interpolations, debug text merged into the preceding string); each
interpolation fills a 3-slot window `[value, expression text (str constant), spec str ('' when
absent)]` and `BUILD_INTERPOLATION i, w, conv`; then `BUILD_TEMPLATE dst, i0, #n +X K`.

```python
def f(x, y): return t"a{x!r:>{y}}b{y=}"
```
```text
0  ENTER
1  MOVE r3, r0                   window r3..r5 for x
2  LOAD_CONST r4, K0='x'
3  LOAD_CONST r6, K1='>'
4  FORMAT_VALUE r7, r1, r1 +X NONE
6  BUILD_STR r5, r6, #2
7  BUILD_INTERPOLATION r2, r3, REPR
8  MOVE r4, r1                   window r4..r6 for y
9  LOAD_CONST r5, K2='y'
10 LOAD_CONST r6, K3=''
11 BUILD_INTERPOLATION r3, r4, REPR
12 BUILD_TEMPLATE r2, r2, #2 +X K6=('a', 'by=', '')   K4='a', K5='by=' precede it
14 RETURN r2
```

#### 2.2.10 Displays

Without starred items: elements into a window, `BUILD_LIST/TUPLE/SET w, #n`; dict:
a nonempty window of distinct constant string keys needs only value registers and
`BUILD_DICT_SHAPE`. Computed or repeated keys keep their pair window and `BUILD_DICT`.
An empty local display immediately followed by a literal-key assignment can start with spare
inline slots. Adding an already-interned exact key can then reuse a bounded transition if all
prior key objects still match by identity; other writes use ordinary dict insertion.
A tuple of literals is a constant. When every
element is a bare name of a fast local proven bound and the locals occupy consecutive slots in
element order (`(dx, dy, dz)`, `[a]`), a list or tuple builder reads them in place
(`BUILD_TUPLE r, r5, #3`) with no copies: reading a bound local has no effect and cannot raise.
`BUILD_SET` keeps the copies (hashing may run Python that rebinds a later local through
`frame.f_locals`). `BUILD_STR` windows of
f-strings share the rule (their elements are never bare names).
With starred items: list → `BUILD_LIST` of the leading items, then `LIST_EXTEND` per `*x` and
`LIST_APPEND` per later item; tuple → the same list, then a call of `tuple`
(`LOAD_COMMON_CONST callee, Tuple` in a call window, `CALL #1`); set → `BUILD_SET` +
`SET_UPDATE`/`SET_ADD`; dict with `**m` → `BUILD_DICT` of the leading pairs, then
`DICT_UPDATE` per `**m`; the `key: value` pairs after a `**` are grouped: each maximal run of
pairs is evaluated into its own dict (`BUILD_DICT_SHAPE` or `BUILD_DICT`), then merged with
`DICT_UPDATE`, so all the run's keys and values are evaluated before any is hashed (oracle:
`{**m, k1(): 1, k2(): 2}` evaluates `k1()`, `k2()`, then hashes both); a run of one pair may
use `DICT_SET` instead.

#### 2.2.11 Walrus

`(y := e)`: evaluate `e`; a fast-local target is written by `e`'s last instruction and the
result is that local (`Slot`); any other target: the value goes to a temporary, is stored, and
the temporary is the result (the name is never reloaded). Inside a comprehension the target
is the enclosing function's binding (the symbol table resolves it). A local that any walrus
in the unit assigns is copied by `pin` when used as a left operand.

#### 2.2.12 `await`, `yield`, `yield from`

```text
await e          GET_AWAITABLE d, e;            delegate(d)        result in d
yield from e     GET_ITER d, e +T(YieldFrom);   delegate(d)        result in d
yield e          YIELD rE, r, VALUE                                result r (the sent value)
yield            LOAD_NONE t; YIELD t, r, VALUE
```

In an async generator a plain `yield` is still `YIELD …, VALUE`; the vm wraps it (1.5.10).

```python
async def f(a): return await a
```
```text
0  ENTER
1  RESUME r2, START
2  GET_AWAITABLE r2, r1
3  LOAD_NONE r3
4  SEND r3, r2, r3 -> 7           (4–5)
6  YIELD r3, r3, DELEGATED
7  MOVE r2, r3
8  RETURN r2
```

#### 2.2.13 Condition context

`expr::branch(cx, e, sense, target)`: literal → `JMP` or nothing; `not` → flip; `and`/`or`
→ short-circuit labels; single comparison → `BR_CMP_VV/VK`; chained → one `BR_CMP` per link
(middle operands pinned); `NamedExpr` → store then branch on the value; anything else →
`BR_TRUE`/`BR_FALSE` on the value.

### 2.3 Statements

#### 2.3.1 Expression statements

Literals emit nothing (docstrings are handled by the unit). Everything else: evaluate,
`discard`. Interactive mode (`Compiler::interactive()`), module level only: a call of
`K=Intrinsic::PrintExpr` with the value instead, literals included.

#### 2.3.2 Assignment

The value is evaluated first and pinned (unless it is a single fast-local target, which the
value's last instruction writes directly). Targets are assigned left to right; each target's
sub-expressions (object, key) are evaluated when that target is assigned, after the value:

| Target | Lowering |
|---|---|
| name | `store_name` |
| `o.a` | evaluate `o`, `STORE_ATTR v, o, @a`; `note_attribute_store` |
| `o[k]` | evaluate `o` (pinned), `k`, `SET_ITEM v, o, k` (`SET_ITEM_K` for a literal key) |
| `o[lo:hi]` | slice built as 2.2.5, `SET_ITEM` |
| `a, b` / `[a, b]` | `UNPACK w, v, #2`, then each target from its window slot; when every target is a distinct fast local and their slots are consecutive in target order, `UNPACK a, v, #2` writes them directly (UNPACK writes its window only after fetching every item, so on failure no target is assigned, as with CPython's stores) |
| `a, *b, c` | `UNPACK_EX w, v, #1 +X #1`, `b` gets the list |

`x = y = e`: `e` once into a temporary, then `x`, then `y`. `a, b = b, a` (equal-length tuple
displays on both sides, no starred items): the right items are evaluated in order and stored
without building a tuple. When the targets are distinct fast locals (so no store can raise
and the store order is unobservable), the last item is computed straight into its target,
literals are stored as literals, and an earlier item that is a local read in place stays
where it is unless the direct write or an earlier store changes that local; everything else
goes through temporaries. `a, b = b, a` is `MOVE t, b; MOVE b, a; MOVE a, t`; `up, down =
r + c, r - c` is `ADDVV t, r, c; SUBVV down, r, c; MOVE up, t`. Otherwise every item goes
to a temporary first. `x = a if c else b` with a fast-local `x`: `branch(c, IfFalse, else)`,
`a` into `x`, `JMP end`, `else:` `b` into `x` (each arm's last instruction writes `x`; no join
temporary). Compile errors: `multiple starred expressions in assignment`,
`starred assignment target must be in a list or tuple`, `can't use starred expression here`.

```python
def f(c):
    a, *b = x = c()
```
```text
0  ENTER
1  MOVE r6, r0                   window r4..r7, B = r8
2  CALL r4, r8, #0 +C0           value pinned in r4
4  UNPACK_EX r5, r4, #1 +X #0    a -> r5, b -> r6
6  MOVE r1, r5
7  MOVE r2, r6
8  MOVE r3, r4                   x
9  RETURN_NONE
```

#### 2.3.3 Augmented assignment

The target is evaluated once:

| Target | Lowering |
|---|---|
| fast local `x` | `I<op>VV/VK x, x, v` (writes `x` on success) |
| other name | load, `I<op>`, store |
| `o.a` | `o` pinned, `LOAD_ATTR t, o, @a`, `I<op> t, t, v`, `STORE_ATTR t, o, @a` (two attribute sites) |
| `o[k]` | `o`, `k` pinned, `GET_ITEM t, o, k`, `I<op>`, `SET_ITEM t, o, k` |

Augmented assignment does not call `note_attribute_store`.

```python
def f(a, i): a[i] += 1
```
```text
0  ENTER
1  GET_ITEM r2, r0, r1 +I0
3  IADDVK r2, r2, K0=1
4  SET_ITEM r2, r0, r1 +I1
6  RETURN_NONE
```

#### 2.3.4 Annotated assignment and `__annotate__` (PEP 649/749)

In a function: the annotation is never evaluated; with a value it is a plain assignment; a
target that is not a simple name with no value evaluates and discards its sub-expressions
(`a.b: int` loads `a`; `a[i]: int` loads `a` and `i`).

In a module or class body:
- the annotation is not evaluated; a value is assigned; non-simple targets as above;
- if the scope has `HAS_CONDITIONAL_ANNOTATIONS`, each simple-name annotation records its
  index (source order among the scope's simple-name annotations) when executed:
  `__conditional_annotations__.add(i)` — module: `LOAD_NAME`, `LOAD_SMALLINT`, `SET_ADD`;
  class: the `__conditional_annotations__` cell (`LOAD_CELL`).

The `__annotate__` function is the scope `ScopeKey::ModuleAnnotations` /
`Annotations(class stmt)` / `Annotations(def stmt)`, one positional-only parameter
(`argcount = posonly = 1`, so `f.__annotate__(format=1)` is a `TypeError` as in CPython; slot
named `format`, renamed from `.format` with `set_slot_name`):

```text
BR_CMP_VK format, K=2, GT|IfFalse -> body
LOAD_COMMON_CONST t, NotImplementedError
RAISE t, t, EXC
body: keys and values in a pairs window; BUILD_DICT; RETURN
```

Keys are the (mangled) names, values the annotation expressions evaluated in the annotation
scope (`LOAD_FROM_DICT_OR_GLOBALS` with `__classdict__` in class-visible scopes). A function's
dict: positional-or-keyword parameters, positional-only, `*args`, keyword-only, `**kwargs`,
then `'return'` (CPython's order, 2.4.1; not `co_varnames` order).
A conditional entry `i` is included only if `i in __conditional_annotations__`:
`LOAD_SMALLINT t, i`; the set into `s` (`LOAD_GLOBAL` in the module's function,
`LOAD_CELL` of the `__conditional_annotations__` cell in a class's); `BR_CMP_VV t, s,
IN|IfFalse → skip`; the pair is then added with `DICT_SET` to a dict started with
`BUILD_DICT d, d, #0` (a function's or an unconditional scope's dict uses one `BUILD_DICT`
of all pairs).
The class's `__annotate__` reaches that cell as a free variable that the symbol table does
not declare (CPython's compiler adds it on the fly too): for `Annotations(class stmt)` when
the class scope has `HAS_CONDITIONAL_ANNOTATIONS` and future annotations are off, the core's
frame layout appends a closure cell `__conditional_annotations__` after the sorted
symbol-table free variables (oracle: `co_freevars == ('__classdict__', 'aa', 'zz',
'__conditional_annotations__')`), so `cx.cell("__conditional_annotations__")` resolves in the
annotate unit and `finish_function` captures the class's slot cell of that name. The module's
`__annotate__` has no such cell; it reads the global with `LOAD_GLOBAL`.

Where it is stored: a module stores it as `__annotate__` at the **start** of the body (in
`annotations_prelude`, after `__conditional_annotations__ = set()` when needed); a class
stores it as `__annotate_func__` at the **end** of the body; a function gets it through
`MAKE_FUNCTION`'s `ANNOTATE` input. The module prelude runs before the docstring's
`STORE_NAME __doc__` (oracle: `exec` of `'''doc'''` + `x: int = 1` leaves the namespace
keys `__annotate__, __conditional_annotations__, __doc__, x`).

**`from __future__ import annotations`** (`Compiler::future_annotations()`): annotation text
is CPython's `_PyAST_ExprAsUnicode` rendering (the `ast.unparse` form) as a str constant.
- A function keeps its `__annotate__` (an `ANNOTATE` input) whose dict values are those str
  constants (oracle: `f.__annotations__ == {'a': 'int', 'return': 'C'}`).
- A module or class body gets **no** `__annotate__`/`__annotate_func__`. When the body
  contains annotated assignments (anywhere in it, dead code and nested blocks included, not
  in nested scopes; oracle: `if 0: x: int` still creates it), `annotations_prelude` emits,
  after `__conditional_annotations__ = set()` (still created when the scope has
  `HAS_CONDITIONAL_ANNOTATIONS`), CPython's `SETUP_ANNOTATIONS`:
  `LOAD_LOCALS m; BR_CMP_VK m, K='__annotations__', IN|IfTrue|KLeft -> done;
  BUILD_DICT d, d, #0; STORE_NAME d, '__annotations__'; done:`.
- Each simple-name annotated statement (`definition::future_annotation(cx, stmt)`, called
  by the statement compiler (P2) after the value, if any, is assigned) evaluates the str
  constant, then `LOAD_NAME t, __annotations__`, then stores
  `__annotations__['<mangled name>'] = '<text>'` (an item store); it does not record a
  `__conditional_annotations__` index. Non-simple targets evaluate their sub-expressions as
  above and store nothing.

#### 2.3.5 `del`, `assert`, `raise`, `return`, `global`, `nonlocal`, `pass`

- `del x` → `delete_name`; `del o.a` → `DELETE_ATTR`; `del o[k]` → `DEL_ITEM`; tuples and
  lists left to right.
- `assert t, m` → `branch(t, IfTrue, ok)`; `m` into a register; `ASSERT_FAIL rM, 0`;
  without a message `ASSERT_FAIL rT, ASSERT_NO_MESSAGE` (A any register). `ok:`. With
  `Compiler::optimize() >= 1` the statement lowers to nothing (neither `t` nor `m`).
- `raise` → `RAISE rT, rT, 0`; `raise e` → `RAISE rE, rE, EXC`; `raise e from c` →
  `RAISE rE, rC, EXC|CAUSE` (`e` evaluated before `c`).
- `return v` → `v` pinned to a temporary when any non-loop block is open, then
  `leave_blocks(0)`, then `RETURN`/`RETURN_NONE`. Errors: `'return' outside function`;
  `'return' with value in async generator`.
- `global`, `nonlocal`, `pass`: no code.

#### 2.3.6 Imports

`IMPORT_NAME` takes the fromlist in a register and `level << 2 | mode` in C: the mode is
`IMPORT_LAZY` for `lazy import`/`lazy from` (PEP 810), else `IMPORT_EAGER` when the unit is
not the module body, `Unit::try_depth > 0` (a `try` body, an `except`/`except*` clause or the
exceptional copy of a `finally` body; a `finally` body inlined by `break`/`continue`/`return`
sees the depth of its `try`'s enclosing code, as CPython's unwound fblock stack) or the import
is `from … import *`, else `IMPORT_PLAIN`. `IMPORT_FROM` needs the module in `A+1`: allocate a
pair `(r, r+1)`, import into `r+1`.

```python
def f():
    import a.b.c as d
    from ..m import e as g, h
    import k.l
    from n import *        # module level only
```
```text
1  LOAD_NONE r6
2  IMPORT_NAME r5, r6, level=0|EAGER +X N'a.b.c'      pair (r4, r5)
5  IMPORT_FROM r4, N'b'
6  MOVE r5, r4
7  IMPORT_FROM r4, N'c'
8  MOVE r0, r4                              d
9  LOAD_CONST r6, K0=('e', 'h')
10 IMPORT_NAME r5, r6, level=2|EAGER +X N'm'
13 IMPORT_FROM r4, N'e'  ; store g
…  IMPORT_FROM r4, N'h'  ; store h
…  LOAD_NONE …; IMPORT_NAME r, …, level=0|EAGER +X N'k.l'; store k  (the top package)
module: … IMPORT_NAME r, K=('*',), level=0|EAGER +X N'n'; IMPORT_STAR r
```

`import a.b` binds `a`; `import a.b as c` walks the chain with `IMPORT_FROM` (CPython 3.15);
`from __future__ import x` is an ordinary import.

#### 2.3.7 `if`

`branch(test, IfFalse, else)`, body, `JMP end` (only if `orelse` is not empty; dropped when
the body end is dead), `else:` orelse, `end:`. A literal test still lowers both branches; the
dead one is dropped (2.0).

#### 2.3.8 `while` (rotated; the conditional branch is the back edge)

```text
      (loop label created here)
      JMP cond
body: …                            loop header
cond: branch(test, IfTrue, body)   continue -> cond
      … else clause …
end:                               break -> end
```

`while True:` (a true literal): `NOP` (the line marker, once per entry), `body: … JMP body`
with no test, the `JMP` carrying the `while` line; the `else` clause is still lowered after
the `JMP` and dropped as dead. A false literal: `JMP else`, the body lowered (with its `Loop`
block) and dropped, then the `else` clause; the `JMP` is then a jump to the next instruction
and becomes the `while` line's marker (2.0), so a `NOP` and the `else` clause remain.

```python
def f(a):
    while a:
        a -= 1
```
```text
0  ENTER
1  JMP -> 3
2  ISUBVK r0, r0, K0=1
3  BR_TRUE r0 -> 2
4  RETURN_NONE
loops: 2
```

#### 2.3.9 `for` (rotated; `ITER_NEXT` is the back edge)

```text
      GET_ITER it, iterable
      JMP next
body: target ← item                loop header (item arrives from ITER_NEXT)
      …
next: ITER_NEXT item, it -> body    continue -> next
      … else clause …              falls through when exhausted
end:                               break -> end
```

`item` is the target's own slot when the target is a plain fast local, else a temporary the
body stores from (`begin_for`/`end_for`). The iterator register lives until `end`.

```python
def f(a):
    for x in a:
        if x: break
        g(x)
    else:
        h()
```
```text
0  ENTER
1  GET_ITER r2, r0 +T0
3  JMP -> 9
4  BR_TRUE r1 -> 14                 break: `BR_FALSE -> 6; JMP -> 14` inverted (2.0)
5  LOAD_GLOBAL r5, @g              window r3..r6, B = r7
6  MOVE r7, r1
7  CALL r3, r7, #1 +C0
9  ITER_NEXT r1, r2, T0 -> 4
11 LOAD_GLOBAL r5, @h
12 CALL r3, r7, #0 +C1
14 RETURN_NONE
loops: 4
```

`break`/`continue`: find the innermost `Loop` block (index `j`), `leave_blocks(j + 1)`, jump
to `break_to`/`continue_to`. Outside a loop: `'break' outside loop`, `'continue' not properly
in loop` (the loop of an enclosing function does not count).

#### 2.3.10 `async for`

Not rotated (each step awaits):

```text
      GET_AITER it, iterable +T(AsyncFor)
      exc = new temporary
top:  AITER_NEXT d, it -> exit       loop header; d the newest temporary
      [region -> H exc]
      delegate(d)                    the awaited item
      [end region]
      target ← item; body
      JMP top                        continue -> top
H:    LOAD_CONST c, K=Intrinsic(StopAsyncIteration)
      EXC_MATCH c, exc, c
      BR_TRUE c -> exit              (lowered as BR_FALSE c -> re; JMP exit, inverted by 2.0)
re:   RERAISE exc, 0
exit: … else clause …
end:                                 break -> end
```

```python
async def f(a):
    async for x in a:
        g(x)
```
```text
0  ENTER
1  RESUME r3, START
2  GET_AITER r3, r1 +T0
4  AITER_NEXT r5, r3, T0 -> 20
6  LOAD_NONE r6
7  SEND r6, r5, r6 -> 10
9  YIELD r6, r6, DELEGATED
10 MOVE r2, r6                     the delegate's MOVE, retargeted to x
11 LOAD_GLOBAL r7, @g              window r5..r8, B = r9
12 MOVE r9, r2
13 CALL r5, r9, #1 +C0
15 JMP -> 4
16 LOAD_CONST r5, K0=StopAsyncIteration
17 EXC_MATCH r5, r4, r5
18 BR_TRUE r5 -> 20
19 RERAISE r4, 0
20 RETURN_NONE
exceptions: [6, 11) -> 16 exc r4
loops: 4
```

### 2.4 Definitions

#### 2.4.1 Functions

Order of evaluation (CPython): decorators (outermost first), positional defaults, keyword-only
defaults, the `__annotate__` function, then the function object; decorators are applied
innermost first. Lowering: each decorator `d_i` is evaluated into the callee slot of its own
call window, windows nested in source order, each later window opened above the reserved
argument slot of the previous one; the function goes into the innermost window's argument
slot; finishing the windows innermost first applies the decorators. Then `store_name`.

Inputs (`function_input`, in this order, each only when present): `Defaults` (a tuple: a
`Tuple` constant when all defaults are literals, else `BUILD_TUPLE`), `KwDefaults` (a dict of
the keyword-only parameters that have defaults, `BUILD_DICT`, keys are the parameter names),
`Annotate` (the `Annotations(stmt)` scope compiled as in 2.3.4 when any parameter or the
return is annotated; parameter names in keys are mangled; the dict's key order is CPython's,
not `co_varnames` order: positional-or-keyword parameters, then positional-only, `*args`,
keyword-only, `**kwargs`, `return` — oracle: `def f(a: 1, /, b: 2, *c: 3)` gives keys
`b, a, c`), `TypeParams` (2.4.4). The body is
`nested_unit(ScopeKey::Function(stmt), …)`; a docstring (first statement a str literal) is
cleaned (2.1) and recorded with `set_docstring`, and the statement emits nothing.

```python
@deco
def f(a, /, b=1, *c, d, e=2, **g) -> int: pass
```
```text
module:
0  ENTER
1  LOAD_NAME r3, N'deco'                  window r1..r4, B = r5
2  LOAD_CONST r6, K1=(1,)                 Defaults        (K0 = 1)
3  LOAD_CONST r8, K2='e'
4  LOAD_SMALLINT r9, 2
5  BUILD_DICT r7, r8, #1                  KwDefaults
6  MAKE_FUNCTION r8, K3=<code __annotate__>, K4=spec{base r9, cells 0}      Annotate
7  MAKE_FUNCTION r5, K5=<code f>, K6=spec{DEFAULTS|KWDEFAULTS|ANNOTATE, base r6, cells 0}
8  CALL r1, r5, #1 +C0
10 STORE_NAME r1, N'f'
11 RETURN_NONE
f:  argcount 2, posonly 1, kwonly 2, flags OPTIMIZED|NEWLOCALS|VARARGS|VARKEYWORDS,
    slots a b d e c g
0  ENTER
1  RETURN_NONE
__annotate__:  slot r0 format
0  ENTER
1  BR_CMP_VK r0, K0=2, GT|IfFalse -> 5
3  LOAD_COMMON_CONST r1, NotImplementedError
4  RAISE r1, r1, EXC
5  LOAD_CONST r1, K1='return'
6  LOAD_GLOBAL r2, @int
7  BUILD_DICT r1, r1, #1
8  RETURN r1
```

#### 2.4.2 Closures and cells

A function-like scope's `Cell` symbols are slot cells made by the prologue (`MAKE_CELL`,
`KEEP` for parameters); its `Free` symbols are closure cells, ordered by name in code-point
order as CPython's `co_freevars` (oracle: `('Z', 'a', 'b')`), followed by core-added free
variables (2.3.4: a class `__annotate__`'s `__conditional_annotations__`). `finish_function` emits one
`CELL_REF` per free variable of the child, in the child's closure order, after the optional
inputs (2.1 shows `g`/`h`).

```python
def outer(y):
    def inner(): return y
    return inner
```
```text
outer:  r0 y (cell U0), r1 inner
0  ENTER
1  MAKE_CELL r0, KEEP
2  CELL_REF r2, U0 y
3  MAKE_FUNCTION r1, K0=<code inner>, K1=spec{base r2, cells 1}
4  RETURN r1
inner:  U0 y (closure 0)        qualname outer.<locals>.inner
0  ENTER
1  LOAD_CELL r0, U0 y
2  RETURN r0
```

#### 2.4.3 Classes

The class statement calls `__build_class__` through an ordinary call window: callee
`LOAD_BUILD_CLASS`, arguments: the body function (`MAKE_FUNCTION` of the `Class(stmt)` unit,
with closure cells), the name (str constant), the bases, then keywords (`CALL_KW`). P3 stages
the body function and the name, then hands the window to P1's `call_args` with the bases and
keywords; when they contain `*`/`**`, `call_args` calls `pack_positional` so the two staged
arguments become the head of `CALL_EX`'s positional list (2.2.6):
`BUILD_LIST B, B, #2; LIST_EXTEND B, bases…; …; BUILD_DICT B+1 …; DICT_MERGE B+1, …;
CALL_EX dst, B, B`. Decorators as for functions.

Class body unit (slot 0 = namespace; hidden cells per 1.1), in this order:

1. `__module__` = `LOAD_NAME __name__`; `__qualname__` = str constant; `__firstlineno__` =
   the unit's first line (`LOAD_SMALLINT`), each `STORE_NAME`.
2. Generic class: `__type_params__` = `LOAD_LOCALS m; LOAD_FROM_DICT_OR_DEREF t, m,
   U .type_params +N'.type_params'`, `STORE_NAME`.
3. `NEEDS_CLASSDICT`: `LOAD_LOCALS t; STORE_CELL U __classdict__, t`.
4. Docstring, cleaned (2.1): `STORE_NAME __doc__`.
5. `HAS_CONDITIONAL_ANNOTATIONS`: `BUILD_SET t, t, #0; STORE_CELL U __conditional_annotations__, t`.
6. The body statements (`note_attribute_store` collects `self.x = …` targets of the methods).
7. Annotations present: the `__annotate__` function (`Annotations(class stmt)`), stored as
   `__annotate_func__`.
8. `__static_attributes__` = `Tuple` constant of the sorted collected names
   (`take_static_attributes`).
9. `NEEDS_CLASSDICT`: `CELL_REF t, U __classdict__; STORE_NAME t, __classdictcell__`.
10. `NEEDS_CLASS_CLOSURE`: `CELL_REF t, U __class__; STORE_NAME t, __classcell__; RETURN t`;
    else `RETURN_NONE`.

```python
@d
class C(B, metaclass=M):
    x: int = 1
    def m(self): return __class__
```
```text
module:
0  ENTER
1  LOAD_NAME r3, N'd'                     window r1..r4, B = r5
2  LOAD_BUILD_CLASS r8, @__build_class__  window r6..r9, B = r10
3  MAKE_FUNCTION r10, K0=<code C>, K1=spec{base r11, cells 0}
4  LOAD_CONST r11, K2='C'
5  LOAD_NAME r12, N'B'
6  LOAD_NAME r13, N'M'
7  CALL_KW r5, r10, #4 +C0                kwnames K3=('metaclass',)
9  CALL r1, r5, #1 +C1
11 STORE_NAME r1, N'C'
12 RETURN_NONE
C:  r0 .locals, r1 __class__ (U0), r2 __classdict__ (U1)
0  ENTER
1  MAKE_CELL r1, 0
2  MAKE_CELL r2, 0
3  LOAD_NAME r3, N'__name__'
4  STORE_NAME r3, N'__module__'
5  LOAD_CONST r3, K0='C'
6  STORE_NAME r3, N'__qualname__'
7  LOAD_SMALLINT r3, 1
8  STORE_NAME r3, N'__firstlineno__'
9  LOAD_LOCALS r3
10 STORE_CELL U1 __classdict__, r3
11 LOAD_SMALLINT r3, 1
12 STORE_NAME r3, N'x'
13 CELL_REF r3, U0 __class__
14 MAKE_FUNCTION r3, K1=<code m>, K2=spec{base r3, cells 1}
15 STORE_NAME r3, N'm'
16 CELL_REF r3, U1 __classdict__
17 MAKE_FUNCTION r3, K3=<code __annotate__>, K4=spec{base r3, cells 1}
18 STORE_NAME r3, N'__annotate_func__'
19 LOAD_CONST r3, K5=()
20 STORE_NAME r3, N'__static_attributes__'
21 CELL_REF r3, U1 __classdict__
22 STORE_NAME r3, N'__classdictcell__'
23 CELL_REF r3, U0 __class__
24 STORE_NAME r3, N'__classcell__'
25 RETURN r3
m:  r0 self; U0 __class__ (closure 0); flags …|METHOD
0  ENTER
1  LOAD_CELL r1, U0 __class__
2  RETURN r1
C.__annotate__:  r0 format; U0 __classdict__ (closure 0)
0  ENTER
1  BR_CMP_VK r0, K0=2, GT|IfFalse -> 5
3  LOAD_COMMON_CONST r1, NotImplementedError
4  RAISE r1, r1, EXC
5  LOAD_CONST r1, K1='x'
6  LOAD_CELL r3, U0 __classdict__
7  LOAD_FROM_DICT_OR_GLOBALS r2, r3, N'int'
8  BUILD_DICT r1, r1, #1
9  RETURN r1
```

#### 2.4.4 Type parameters and type aliases (PEP 695/696)

A generic `def`, `class` or `type` runs its `TypeParams(stmt)` unit as a function called
immediately; its result is what the statement binds. A generic `def`'s unit always has a
`.defaults` parameter (the symbol table declares it), passed the positional-defaults tuple, or
`None` when there are none (unobservable), plus a `.kwdefaults` parameter when the function
has keyword-only defaults; both are evaluated outside, before the unit's function is made. A
generic `class` or `type` unit takes no arguments. The unit's `first_line` is the first
decorator's line when the definition is decorated (CPython's `co_firstlineno`).
Inside, in order, for each parameter: create it with the intrinsic (`TypeVar(name)`,
`TypeVarWithBound(name, fn)` / `TypeVarWithConstraints(name, fn)` where `fn` is the
`TypeParamBound{owner, index}` unit made with `MAKE_FUNCTION` (a tuple bound means
constraints), `ParamSpec`, `TypeVarTuple`; a default: `SetTypeParamDefault(tp, fn)` with the
`TypeParamDefault` unit) and `STORE_CELL`/store it to its name; then `.type_params` = the
tuple of them. Bound, constraint, default and alias-value units take one positional-only
parameter `.format` (`argcount = posonly = 1`), are made with a `Defaults` input of the
constant `(1,)` (CPython: `T.evaluate_bound.__defaults__ == (1,)`), and start with the
`format > 2` check of 2.3.4. A type parameter without a default after one with a default is
rejected at code generation: `non-default type parameter 'U' follows default type parameter`
at that parameter's span.

- def: `MAKE_FUNCTION` with the `Defaults`/`KwDefaults` inputs from the parameters, `Annotate`,
  `TypeParams` = the tuple; `RETURN` it. Decorators are applied outside, to the call's result.
- class: `__build_class__(body, name, *bases, SubscriptGeneric(.type_params), **kw)` where the
  generic base is computed into its argument slot through a nested call window; `RETURN` the
  class.
- `type A[V] = e`: `TypeAlias('A', .type_params, value_fn)`; non-generic `type A = e`:
  `TypeAlias('A', None, value_fn)` directly in the enclosing scope.

```python
type A = list[int]
```
```text
module:
0  ENTER
1  LOAD_CONST r3, K0=Intrinsic(TypeAlias)   window r1..r4, B = r5
2  LOAD_CONST r5, K1='A'
3  LOAD_NONE r6
4  LOAD_CONST r8, K2=(1,)                   Defaults
5  MAKE_FUNCTION r7, K3=<code A>, K4=spec{DEFAULTS, base r8, cells 0}
6  CALL r1, r5, #3 +C0
8  STORE_NAME r1, N'A'
9  RETURN_NONE
A:  argcount 1, posonly 1, r0 .format
0  ENTER
1  BR_CMP_VK r0, K0=2, GT|IfFalse -> 5
3  LOAD_COMMON_CONST r1, NotImplementedError
4  RAISE r1, r1, EXC
5  LOAD_GLOBAL r1, @list
6  LOAD_GLOBAL r2, @int
7  GET_ITEM r1, r1, r2 +I0
9  RETURN r1
```

```python
def first[T](xs: list[T]) -> T: return xs[0]
```
```text
module:
0  ENTER
1  LOAD_NONE r5                           .defaults = None (window r1..r4, B = r5)
2  MAKE_FUNCTION r3, K0=<code <generic parameters of first>>, K1=spec{base r6, cells 0}
3  CALL r1, r5, #1 +C0
5  STORE_NAME r1, N'first'
6  RETURN_NONE
<generic parameters of first>:  argcount 1, r0 .defaults, r1 T (cell U0)
0  ENTER
1  MAKE_CELL r1, 0
2  LOAD_CONST r4, K0=Intrinsic(TypeVar)   window r2..r5, B = r6
3  LOAD_CONST r6, K1='T'
4  CALL r2, r6, #1 +C0
6  STORE_CELL U0 T, r2
7  CELL_REF r3, U0 T
8  MAKE_FUNCTION r2, K2=<code __annotate__>, K3=spec{base r3, cells 1}     Annotate
9  LOAD_CELL r4, U0 T
10 BUILD_TUPLE r3, r4, #1                                                   TypeParams
11 MAKE_FUNCTION r2, K4=<code first>, K5=spec{ANNOTATE|TYPE_PARAMS, base r2, cells 0}
12 RETURN r2
```

#### 2.4.5 Generators, coroutines, async generators

The symbol table's flags decide the code flags; the prologue ends with `RESUME`; `yield`,
`await`, `yield from` as 2.2.12; `return v` is a normal `RETURN` (the vm turns it into
`StopIteration(v)` etc.). An async generator returning a value is the compile error
`'return' with value in async generator`. Nothing else differs.

### 2.5 Exception constructs

Every handler receives the exception in a register reserved before its region opens (the
region's `exc_dst`) and kept until the handler code ends.

#### 2.5.1 `try` / `except` / `else` / `finally`

```text
[F: -> FH exc ef]                    only with finally; block Finally{finalbody}
  [H: -> HH exc e]  body  [end H]
  else clause
  JMP after
HH: EXC_ENTER s, e
  [C: -> CH exc c]                   block Handler{saved: s, name}
    per clause: class -> EXC_MATCH m, e, cls; BR_FALSE m -> next
                name: store e
                [N: -> NH exc x]  clause body  [end N]        only with a name
                EXC_LEAVE s; name = None; del name; JMP after
           NH:  name = None; del name; RERAISE x
           next:
    RERAISE e                       no clause matched (a bare `except:` is last and needs no test)
  [end C]
CH: EXC_LEAVE s; RERAISE c
after:
[end F]
finally body (normal copy); JMP end           dropped when unreachable (still lowered)
FH: EXC_ENTER s2, ef
  [C2: -> C2H exc c2]  finally body  [end C2]   block Handler{saved: s2, name: None}
  EXC_LEAVE s2; RERAISE ef
C2H: EXC_LEAVE s2; RERAISE c2
end:
```

The `finally` body seen by an exception runs with that exception handled (`sys.exception()`
inside is it: oracle `finally sees ZeroDivisionError`).

```python
def f():
    try:
        g()
    except E as e:
        h(e)
    else:
        k()
    finally:
        z()
```
```text
r0 e;  ef r1, e r2, s r3, c r4, x r5
0  ENTER
1  NOP                               the `try:` line marker (§2.0)
2  LOAD_GLOBAL r5, @g
3  CALL r3, r7, #0 +C0
5  LOAD_GLOBAL r5, @k
6  CALL r3, r7, #0 +C1
8  JMP -> 28
9  EXC_ENTER r3, r2
10 LOAD_GLOBAL r5, @E
11 EXC_MATCH r5, r2, r5
12 BR_FALSE r5 -> 25
13 MOVE r0, r2
14 LOAD_GLOBAL r8, @h
15 MOVE r10, r0
16 CALL r6, r10, #1 +C2
18 EXC_LEAVE r3
19 LOAD_NONE r0
20 DELETE_LOCAL r0
21 JMP -> 28
22 LOAD_NONE r0
23 DELETE_LOCAL r0
24 RERAISE r5, 0
25 RERAISE r2, 0
26 EXC_LEAVE r3
27 RERAISE r4, 0
28 LOAD_GLOBAL r4, @z                e is released: window r2..r5, B = r6
29 CALL r2, r6, #0 +C3
31 JMP -> 40
32 EXC_ENTER r2, r1
33 LOAD_GLOBAL r6, @z
34 CALL r4, r8, #0 +C4
36 EXC_LEAVE r2
37 RERAISE r1, 0
38 EXC_LEAVE r2
39 RERAISE r3, 0
40 RETURN_NONE
exceptions:
  [2, 5)   -> 9   exc r2
  [5, 10)  -> 32  exc r1
  [10, 14) -> 26  exc r4
  [14, 18) -> 22  exc r5
  [18, 26) -> 26  exc r4
  [26, 28) -> 32  exc r1
  [33, 36) -> 38  exc r3
```

#### 2.5.2 `return`, `break`, `continue` through `finally`, `with` and handlers

`leave_blocks(k)` runs, innermost first, each open non-loop block's normal exit with the
regions and blocks that were active outside it, and stops as soon as `Compiler::is_reachable()`
is false (a cleanup ended in `RETURN`/`RAISE`, e.g. a `finally` that returns); the block stack
is the same afterwards whatever the cleanups did. The caller (`break`, `continue`, `return`)
then emits its own `JMP`/`RETURN` unconditionally; when a cleanup ended control it is dropped
as dead code. Exits: `Finally` → a copy of the finally body;
`With{exit, asynchronous, location}` → at `location` (the context expression's), `LOAD_NONE n;
WITH_EXIT t, exit, n` (async: `ASYNC_WITH_EXIT` + `delegate`), result discarded, then the
current location restored; `Handler{s, name}` → `EXC_LEAVE s` and, with a name, `name = None; del name`.
`return v` pins `v` first, so the cleanups cannot clobber it, and a `return` inside a cleanup
replaces the pending one (CPython semantics). `break`/`continue` inside a `finally` body that
runs for an exception drop the exception (`Handler` exit).

```python
def f():
    try:
        return g()
    finally:
        z()
```
```text
0  ENTER
1  NOP                               the `try:` line marker (§2.0)
2  LOAD_GLOBAL r4, @g                window r2..r5, B = r6
3  CALL r2, r6, #0 +C0               return value pinned in r2
5  LOAD_GLOBAL r5, @z                the finally copy (no region)
6  CALL r3, r7, #0 +C1
8  RETURN r2
9  EXC_ENTER r2, r1                  FH; the normal-path copy was lowered but dropped as dead
10 LOAD_GLOBAL r6, @z
11 CALL r4, r8, #0 +C2
13 EXC_LEAVE r2
14 RERAISE r1, 0
15 EXC_LEAVE r2
16 RERAISE r3, 0
exceptions:  [2, 5) -> 9 exc r1;  [10, 13) -> 15 exc r3
```

`leave_blocks` suspends the regions while the finally copy runs and restores them before the
`RETURN` at 8, so that `RETURN` is again inside `[2, …)`'s region. The emitter never starts an
exception-table entry at a `RETURN`/`RETURN_NONE` (it cannot raise in its frame; it only
extends an adjacent entry of the same handler), so no inert `[8, 9)` entry appears.

#### 2.5.3 `except*`

```text
HH: EXC_ENTER s, e
  [C: -> CH exc c]
    BUILD_LIST raised, raised, #0
    pair (m, rest = m+1); MOVE rest, e
    per clause:
      cls -> t;  EXC_GROUP_SPLIT m, rest, t       (rest updated in place)
      BR_CMP_VK m, K=None, IS|IfTrue -> next
      name: store m
      [N: -> NH exc x]  body  [end N]
      name cleanup; JMP next
      NH: name cleanup; LIST_APPEND raised, x; JMP next
      next:
    LIST_APPEND raised, rest
    EXC_GROUP_MERGE r, e, raised
  [end C]
  BR_CMP_VK r, K=None, IS|IfTrue -> done
  EXC_LEAVE s; RERAISE r, 0
done: EXC_LEAVE s; JMP after
CH: EXC_LEAVE s; RERAISE c
```

`else` and `finally` as 2.5.1. A `break`, `continue` or `return` inside an `except*` clause
is a parse-time error already.

```python
def f():
    try:
        g()
    except* A as e:
        h(e)
```
```text
r0 e;  e r1, s r2, c r3, raised r4, m r5 / rest r6, x r7
0  ENTER
1  NOP                               the `try:` line marker (§2.0)
2  LOAD_GLOBAL r4, @g
3  CALL r2, r6, #0 +C0
5  JMP -> 34
6  EXC_ENTER r2, r1
7  BUILD_LIST r4, r4, #0
8  MOVE r6, r1
9  LOAD_GLOBAL r7, @A
10 EXC_GROUP_SPLIT r5, r6, r7
11 BR_CMP_VK r5, K0=None, IS|IfTrue -> 24
13 MOVE r0, r5
14 LOAD_GLOBAL r10, @h
15 MOVE r12, r0
16 CALL r8, r12, #1 +C1
18 LOAD_NONE r0
19 DELETE_LOCAL r0
20 JMP -> 24
21 LOAD_NONE r0
22 DELETE_LOCAL r0
23 LIST_APPEND r4, r7
24 LIST_APPEND r4, r6
25 EXC_GROUP_MERGE r7, r1, r4
26 BR_CMP_VK r7, K0=None, IS|IfTrue -> 30
28 EXC_LEAVE r2
29 RERAISE r7, 0
30 EXC_LEAVE r2
31 JMP -> 34
32 EXC_LEAVE r2
33 RERAISE r3, 0
34 RETURN_NONE
exceptions:  [2, 5) -> 6 exc r1;  [7, 14) -> 32 exc r3;  [14, 18) -> 21 exc r7;  [18, 26) -> 32 exc r3
```

#### 2.5.4 `with`, multiple items, `async with`

```text
WITH_ENTER x, mgr                     pair x (exit), x+1 (entered value)
[W: -> WH exc e]                        block With{exit: x, asynchronous, location of mgr}
  target ← x+1                         (inside the region: binding failures call __exit__)
  body
[end W]
LOAD_NONE n; WITH_EXIT n, x, n         normal exit, result discarded
JMP end
WH: EXC_ENTER s, e
  [C: -> CH exc c]
    WITH_EXIT t, x, e
    BR_TRUE t -> suppress
    RERAISE e, 0
  [end C]
  suppress: EXC_LEAVE s; JMP end
CH: EXC_LEAVE s; RERAISE c
end:
```

`with a, b:` is `with a: with b:`. `async with`: `ASYNC_WITH_ENTER x, mgr`, then
`delegate(x+1)` gives the entered value; the exits use `ASYNC_WITH_EXIT t, x, ctx` followed by
`delegate(t)` (the exceptional path then truth-tests the awaited result).

```python
def f(m):
    with m as v:
        g()
```
```text
r0 m, r1 v;  pair r2/r3, e r4, s r5, c r6
0  ENTER
1  WITH_ENTER r2, r0
2  MOVE r1, r3
3  LOAD_GLOBAL r7, @g                window r5..r8, B = r9
4  CALL r5, r9, #0 +C0
6  LOAD_NONE r5
7  WITH_EXIT r5, r2, r5
8  JMP -> 17
9  EXC_ENTER r5, r4
10 WITH_EXIT r7, r2, r4
11 BR_TRUE r7 -> 13
12 RERAISE r4, 0
13 EXC_LEAVE r5
14 JMP -> 17
15 EXC_LEAVE r5
16 RERAISE r6, 0
17 RETURN_NONE
exceptions:  [2, 6) -> 9 exc r4;  [10, 13) -> 15 exc r6
```

```python
async def f(m):
    async with m:
        g()
```
```text
r0 .generator, r1 m;  pair r2/r3, e r3 (after the entered value is dropped), s r4, c r5, t r6
0  ENTER
1  RESUME r2, START
2  ASYNC_WITH_ENTER r2, r1
3  LOAD_NONE r4
4  SEND r4, r3, r4 -> 7
6  YIELD r4, r4, DELEGATED
7  MOVE r3, r4                       entered value (unused)
8  LOAD_GLOBAL r6, @g                window r4..r7, B = r8
9  CALL r4, r8, #0 +C0
11 LOAD_NONE r4                      normal exit
12 ASYNC_WITH_EXIT r4, r2, r4
13 LOAD_NONE r5
14 SEND r5, r4, r5 -> 17
16 YIELD r5, r5, DELEGATED
17 MOVE r4, r5
18 JMP -> 32
19 EXC_ENTER r4, r3
20 ASYNC_WITH_EXIT r6, r2, r3
21 LOAD_NONE r7
22 SEND r7, r6, r7 -> 25
24 YIELD r7, r7, DELEGATED
25 MOVE r6, r7
26 BR_TRUE r6 -> 28
27 RERAISE r3, 0
28 EXC_LEAVE r4
29 JMP -> 32
30 EXC_LEAVE r4
31 RERAISE r5, 0
32 RETURN_NONE
exceptions:  [8, 11) -> 19 exc r3;  [20, 28) -> 30 exc r5
```

### 2.6 `match`

The subject is evaluated once and pinned. Each `case` compiles its pattern against the
subject register with a *fail* label; on success the captures are bound, the guard is tested
(`branch(guard, IfFalse, fail)`), the body runs and jumps to the end. Captures are first
collected in temporaries and bound only after the whole pattern succeeded, in the order the
names first appear in the pattern (an or-pattern: its first alternative's order) — oracle:
`{'k': v, 'j': w, **rest}` binds `v, w, rest`.

| Pattern | Lowering against register `s` |
|---|---|
| `_` | nothing |
| capture `x` | capture `s` |
| value `1`, `a.b` | `BR_CMP_VK s, K, EQ|IfFalse → fail` (`BR_CMP_VV` for a dotted name, evaluated first) |
| `None`/`True`/`False` | `BR_CMP_VK s, K, IS|IfFalse → fail` |
| `p as x` | `p`, then capture `s` |
| `p | q` | each alternative into the same capture temporaries, success → `ok`; the last alternative's failure is `fail` |
| `[p, q]` / `(p, q)` | `MATCH_SEQUENCE t, s; BR_FALSE t → fail; GET_LEN n, s; BR_CMP_VK n, K=2, EQ|IfFalse → fail; UNPACK w, s, #2`; sub-patterns on `w`, `w+1` |
| `[p, *r, q]` | as above with `GE` against the non-star count and `UNPACK_EX w, s, #1 +X #1`; `*_` still unpacks (CPython 3.14 behaviour is equivalent) |
| `{k1: p, k2: q, **r}` | `MATCH_MAPPING t, s; BR_FALSE t → fail; GET_LEN n, s; BR_CMP_VK n, K=2, GE|IfFalse → fail`; keys tuple (constant, or `BUILD_TUPLE` of evaluated value-pattern keys); `MATCH_KEYS v, s, keys; BR_CMP_VK v, K=None, IS|IfTrue → fail; UNPACK w, v, #2`; `**r`: `BUILD_DICT r, r, #0; DICT_UPDATE r, s; DEL_ITEM r, key` per key. Zero keys (`{}`, `{**r}`): only `MATCH_MAPPING`, no `GET_LEN` and no `MATCH_KEYS` |
| `C(p, a=q)` | `C` evaluated; `MATCH_CLASS v, s, rC +X K=ClassPattern{1, ['a']}; BR_CMP_VK v, K=None, IS|IfTrue → fail; UNPACK w, v, #2` |

Compile errors (`fail` with the pattern's span): `name capture 'x' makes remaining patterns
unreachable`, `wildcard makes remaining patterns unreachable`, `alternative patterns bind
different names`, `multiple assignments to name 'x' in pattern`, `mapping pattern checks
duplicate key ('k')`, `attribute name repeated in class pattern: a` (at the repeated
keyword sub-pattern's span), `multiple starred names in sequence pattern` (at the whole
sequence pattern's span), `patterns may only match literals and attribute lookups` (an
f-string or t-string value pattern, or an integer-plus-imaginary pattern whose integer cannot
be converted to a float, e.g. `10**400`-sized digits `+1j`), `mapping pattern keys may only
match literals and attribute lookups` (an f-string or t-string key; at the mapping pattern's
span).

A capture of the subject itself (`case x:` or `p as x` at the top level) first snapshots the
subject when its register aliases a variable the bindings may overwrite, so every binding
sees the subject's value before any of them is stored.

```python
def f(x):
    match x:
        case [1, *r] if r: g(r)
        case C(a, b=c): g(c)
        case _: pass
```
```text
r0 x, r1 r, r2 a, r3 c
0  ENTER
1  MATCH_SEQUENCE r4, r0
2  BR_FALSE r4 -> 17
3  GET_LEN r4, r0
4  BR_CMP_VK r4, K0=1, GE|IfFalse -> 17
6  UNPACK_EX r4, r0, #1 +X #0            r4 first item, r5 the list
8  BR_CMP_VK r4, K0=1, EQ|IfFalse -> 17
10 MOVE r1, r5                           bind r
11 BR_FALSE r1 -> 17                      guard
12 LOAD_GLOBAL r6, @g                    window r4..r7, B = r8
13 MOVE r8, r1
14 CALL r4, r8, #1 +C0
16 JMP -> 29
17 LOAD_GLOBAL r4, @C
18 MATCH_CLASS r4, r0, r4 +X K1=ClassPattern{1, ['b']}
20 BR_CMP_VK r4, K2=None, IS|IfTrue -> 29
22 UNPACK r5, r4, #2
23 MOVE r2, r5                           bind a
24 MOVE r3, r6                           bind c
25 LOAD_GLOBAL r6, @g
26 MOVE r8, r3
27 CALL r4, r8, #1 +C1
29 RETURN_NONE                           case _: no code (the case's JMP -> 29 was to the next instruction)
```

### 2.7 Compile-time errors the code generators raise

`Compiler::fail(span, message)` with CPython's messages (oracle-checked); the line is the
span's: `'return' outside function`, `'break' outside loop`, `'continue' not properly in
loop`, `'return' with value in async generator`, `'yield' outside function` (module, class,
or a class body), `multiple starred expressions in assignment`, `starred assignment target
must be in a list or tuple`, `can't use starred expression here`, `non-default type parameter
'U' follows default type parameter` (at that parameter's span, 2.4.4), the pattern errors of
2.6.
Everything else is the parser's or the symbol table's.

**Warnings.** `Compiler::warn(span, message)` records a `frontend::CompileWarning` (text from
the file, as CPython's `_PyCompile_Warn`) in code generation order, before the construct's
operands are lowered; none after the first `fail`, none inside `begin_quiet`/`end_quiet` (the
exceptional copy of a `finally` body: CPython's `c_disable_warning`; a `finally` body inlined by
`break`/`continue`/`return` warns again, as CPython's does). The checks (`src/warnings.rs`,
CPython's `codegen.c`, on the AST as written plus `__debug__` as a constant): `"is" with 'T'
literal. Did you mean "=="?` (`"is not"` … `"!="`, once per comparison, a literal other than
`None`/`True`/`False`/`...` or a tuple of literals), `assertion is always true, perhaps remove
parentheses?` (a non-empty tuple), `'T' object is not callable; perhaps you missed a comma?`,
`'T' object is not subscriptable; …` and `T indices must be integers or slices, not U; …`
(loads only). `compiler::preprocess_warnings(&ast)` issues PEP 765's `'return'|'break'|
'continue' in a 'finally' block` (innermost context a `finally`), which CPython issues before
the symbol table; `compiler::compile_source` runs parse, these, the symbol table and code
generation and returns every warning issued before the result.

---

## Part 3 — Compiler modules

The core (`code`, `operand`, `pool`, `emit`, `flow`, `regs`, `desc`, `names`, `call`,
`closure`, `scan`, `driver`, `opflags`) serves the modules below, which may add private
submodules under `src/<module>/`. Every module function takes `cx: &mut Compiler<'_>` first.
No module emits `LOAD_NAME`/`STORE_NAME` or name opcodes directly for Python names: names go
through `load_name`/`store_name`/`delete_name`.

Common acceptance for P1–P4: `cargo test -p compiler` passes; zero warnings under the
workspace lints; for every corpus program (`corpus/t0`–`t7`) and every module of the oracle's
`Lib/` that `frontend` accepts, `compile` returns `Ok` (or exactly the oracle's compile-time
`SyntaxError` and line) and `verify` accepts every unit; each Part 2 example of the module
compiles to its listed opcode sequence and exception/loop table shape (a test per example).
The corpus is the behavioural acceptance.

### P1 — Expressions: `src/expr.rs`

```rust
pub fn expr(cx: &mut Compiler<'_>, id: ExprId) -> ExprDesc;
pub fn expr_to(cx: &mut Compiler<'_>, id: ExprId, dst: Reg);
pub fn branch(cx: &mut Compiler<'_>, id: ExprId, sense: BranchSense, target: Label);
pub fn call_args(cx: &mut Compiler<'_>, call: CallWindow, args: List<ExprId>, keywords: List<Keyword>) -> ExprDesc;
pub fn tuple_of(cx: &mut Compiler<'_>, elts: List<ExprId>) -> ExprDesc;
```

- Owns every `Expr` variant except `Lambda` and the four comprehensions (2.2.1–2.2.6,
  2.2.9–2.2.13), the folding rules of 2.2.1, the call shapes of 2.2.6 (`call_args` stages
  arguments after a callee — and possibly leading arguments, as `__build_class__` needs — and
  finishes the window), `tuple_of` (a `Tuple` constant when every element is a literal).
- `expr_to` may target `dst` directly with `and`/`or`/`if-else`/calls; `dst` is a fresh
  temporary or a call-window slot, never a live local.
- Calls: P3 `definition::lambda`, `definition::comprehension`; P2 `stmt::store` (walrus to a
  non-name target never happens: walrus targets are names).
- Tests: each 2.2 example; `x + (x := 2)`; `a.b + f()` keeps `a.b` before `f`; `f(*1)`
  vs `f(1, *2)` stage shapes; `(a, *b)` uses `LOAD_COMMON_CONST Tuple`.

### P2 — Simple statements and control flow: `src/stmt.rs`

```rust
pub fn body(cx: &mut Compiler<'_>, stmts: List<StmtId>);
pub fn store(cx: &mut Compiler<'_>, target: ExprId, value: ExprDesc);
```

- Owns `Expr` statements (and interactive display), `Assign`, `AugAssign`, `AnnAssign`
  (recording `__conditional_annotations__` with `Compiler::annotation_index`), `Delete`,
  `Assert`, `Return`, `Global`, `Nonlocal`, `Import`, `ImportFrom`, `If`, `While`, `For`,
  `AsyncFor` (2.3.10, including its `StopAsyncIteration` handler), `Break`, `Continue`,
  `Pass`; dispatches `FunctionDef`/`AsyncFunctionDef`/`ClassDef`/`TypeAlias` to P3 and
  `Try`/`TryStar`/`With`/`AsyncWith`/`Raise`/`Match` to P4. Sets each statement's location.
  Pushes `BlockKind::Loop` for loops; `break`/`continue`/`return` use `leave_blocks`.
- `store` handles every target kind (2.3.2), calls `note_attribute_store` for attribute
  targets, pins `value` before compiling the target's sub-expressions.
- Calls: P1 `expr`, `branch`, `expr_to`; P3 `function_def`, `class_def`, `type_alias`;
  P4 `try_stmt`, `with_stmt`, `raise_stmt`, `pattern::match_stmt`.
- Tests: 2.3 examples; `while True` without a test; `for` with `else`/`break`/`continue`;
  `return` inside loops; the compile errors of 2.7 that belong to statements, with their lines.
  Tests that cross into P4 (`break` through `with`/`finally`) are added once P4 lands.

### P3 — Definitions, scopes, comprehensions, generators: `src/definition.rs` (+ `src/definition/`)

```rust
pub fn function_def(cx: &mut Compiler<'_>, stmt: StmtId);
pub fn class_def(cx: &mut Compiler<'_>, stmt: StmtId);
pub fn type_alias(cx: &mut Compiler<'_>, stmt: StmtId);
pub fn lambda(cx: &mut Compiler<'_>, id: ExprId) -> ExprDesc;
pub fn comprehension(cx: &mut Compiler<'_>, id: ExprId) -> ExprDesc;
pub fn annotations_prelude(cx: &mut Compiler<'_>, key: ScopeKey, body: List<StmtId>);
```

- Owns 2.2.7, 2.2.8, 2.3.4's `__annotate__` functions and `annotations_prelude` (module:
  `__conditional_annotations__ = set()` when the module scope has
  `HAS_CONDITIONAL_ANNOTATIONS`, then `__annotate__` when `ModuleAnnotations` exists), 2.4
  (functions, decorators, closures, classes with the full class-body protocol, type
  parameters, type aliases, generator/coroutine flags come from the core), docstrings,
  `set_slot_name` of `__annotate__`'s `format`, and the `from __future__ import annotations`
  unparser (`src/definition/unparse.rs`: CPython 3.14's `_PyAST_ExprAsUnicode` output,
  checked against `ast.unparse` on the oracle).
- Calls: P1 `expr`, `expr_to`, `tuple_of`, `call_args`, `branch`; P2 `body`, `store`.
- Tests: 2.4 examples; qualnames and `co_flags` of nested defs, lambdas, genexps, methods,
  generic classes against the oracle (`co_qualname`, `co_flags & 0x3ff`); inlined
  comprehension save/restore including the exception path; `__static_attributes__`.

### P4 — Exceptions, `with`, `match`: `src/exception.rs`, `src/pattern.rs`

```rust
// exception.rs
pub fn try_stmt(cx: &mut Compiler<'_>, stmt: StmtId);      // Try and TryStar
pub fn with_stmt(cx: &mut Compiler<'_>, stmt: StmtId);     // With and AsyncWith
pub fn raise_stmt(cx: &mut Compiler<'_>, stmt: StmtId);
pub fn exit_block(cx: &mut Compiler<'_>, block: BlockKind);
// pattern.rs
pub fn match_stmt(cx: &mut Compiler<'_>, stmt: StmtId);
```

- Owns 2.3.5's `raise`, 2.5 and 2.6, including the region and register discipline: each
  region's exception register is a temporary allocated before `push_handler` and released
  after its handler code; `EXC_ENTER`/`EXC_LEAVE` pair on every path out of a handler (normal
  exit, cleanup region, `exit_block`).
- `exit_block` emits a block's normal exit (2.5.2); for `Loop` it is never called.
- Calls: P1 `expr`, `branch`, `tuple_of`; P2 `body`, `store`.
- Tests: 2.5/2.6 examples with their exception tables; `return`/`break`/`continue` through
  nested `finally` + `with` + `except`; `except E as e` deletes `e` on both paths;
  `except*` with two clauses and a bare `raise`; every pattern kind, or-pattern capture order,
  guard after binding, the 2.6 compile errors.

### P5 — Verifier: `src/verify.rs`

```rust
pub fn verify(code: &CodeUnit) -> Result<(), VerifyError>;   // the unit and all children
pub struct VerifyError { pub qualname: Box<str>, pub pc: Option<u32>, pub rule: &'static str, pub detail: String }
impl fmt::Display for VerifyError;  // "<qualname> pc <pc>: <rule>: <detail>"
```

Also owns one line in `driver::compile`: under `cfg(debug_assertions)`, `verify` the module
unit and panic with the error (a compiler bug); the `ts` compilers (`ts::verified`) verify
under the same condition, returning a `CompileError`. The runtime calls `verify` on code loaded
from disk, on a fresh unit before the code cache writes it (ADR 0195), and, in debug builds, on
every code object.

Rules (each failure names its rule id):

| Id | Rule |
|---|---|
| `decode` | Each core byte is a canonical, non-prefix `Op`. Each prefix includes its payload. `WIDE32` requires at least one B or C index past 16 bits and may only extend table indices as selected by the decoded ABC operand roles. Each X word is present; the code ends at an instruction boundary and its length fits `u32` (the PC representation). |
| `enter` | The first instruction is `ENTER`; `ENTER` appears nowhere else. |
| `unused` | `Unused` fields are 0, in the core and in a `WIDE` prefix's matching byte. |
| `reg` | `Reg` operands `< framesize`; checked locals (`LOAD_LOCAL` B, `DELETE_LOCAL` A, `MAKE_CELL` A) `< nlocals`. |
| `window` | Every window (`Fixed`, `Count`, `Pairs`, `UnpackEx`) lies in `[0, framesize)`; call windows have `B >= 4` and `B + args <= framesize` (`CallMethod`: `B + 1 + C`); `R_PACKS` `C + 1 < framesize`; `CALL_EX` has `C == B`; `BUILD_SLICE` has count C in {2, 3}. |
| `const` | `K` operands `< consts.len()`; `MAKE_FUNCTION` B is `Code`, C is `Function`; `MATCH_CLASS` X is `ClassPattern`; `BUILD_TEMPLATE` X is `Template` with C+1 strs; `LOAD_CONST` never loads `Function`, `ClassPattern` or `KwNames`; `docstring`, when set, `< consts.len()`. |
| `name`, `cell` | `N` operands `< names.len()`, `U` operands `< cells.len()`; slot, cell and site descriptor names `< names.len()`. |
| `site` | Site operands `< ` that kind's count; attr, global, call and item sites are each used by at most one instruction (dead code leaves sites unused); an iter site by at most one `GET_ITER`/`GET_AITER` and at most one `ITER_NEXT`/`AITER_NEXT` of the matching kind (`For` ↔ `GET_ITER`/`ITER_NEXT`, `AsyncFor` ↔ `GET_AITER`/`AITER_NEXT`, `YieldFrom` ↔ `GET_ITER` only); `CALL_KW` sites require `kwnames` and `CALL_METHOD` sites may have them (a `KwNames` of at most C names); other call sites have none; `LOAD_BUILD_CLASS`'s global site names `__build_class__`. |
| `flags` | Flag operands take the 1.8 values; `BR_CMP_*` C decodes as `CmpFlags`; `FORMAT_VALUE` without `HAS_SPEC` has `C == B`. |
| `jump` | Every jump target is an instruction start inside the code; every backward target is in `loops`. |
| `fallthrough` | The last instruction is `RETURN`, `RETURN_NONE`, `RAISE`, `RERAISE`, `JMP` or `ASSERT_FAIL`. |
| `exceptions` | Entries sorted by `start`, disjoint, `start < end`; `start`, `end` (or the code length) and `target` are instruction boundaries; `target` is outside `[start, end)`; `exc_dst < framesize`. |
| `positions` | Sorted by `pc`, first `pc` 0, each on an instruction start. |
| `loops` | Sorted, unique, each an instruction start and the target of a backward jump. |
| `live` | `live_tops` is empty or has one entry per code word; the words of one instruction agree; each entry is in `nlocals ..= framesize` and covers every register the instruction touches (guarantee 2 of §1.3.1, implicit registers included). Then a forward may-analysis over the same edges as the liveness (fall-through, jumps, exception edges with `exc_dst` written, the delegated-`YIELD` exit) tracks the temporaries that may hold a written value and those that may have lost it: a temporary is lost at an instruction whose top it is at or above, and a call loses every temporary from its header `B-4` up (the callee frame overwrites them) except its result; a write revives it. Reading a lost temporary is an error (a never-written temporary is not lost: reading one is another rule's concern). |
| `consts-order` | `Tuple`, `FrozenSet`, `Template`, `Slice` refer to earlier constants (`Template` to `Str`s); `KwNames`/`ClassPattern` names `< names.len()`; each `children[i]` is referenced by exactly one `Code(i)`; a `Function` spec's window is inside `framesize` and its `cells` equals the child (the `Code` in the same `MAKE_FUNCTION`)'s closure-cell count. |
| `frame` | `framesize <= MAX_FRAMESIZE` (`0x1_0000`, one slot per register the 16-bit `WIDE` operands can name; the compiler reports a larger frame as `too many registers in one code object`); `slot_names.len() == nlocals <= framesize`; `param_base() + param_count() <= nlocals`; `posonly <= argcount`; cell `Slot(s)` has `s < nlocals`; closure cells are `Closure(0..n)` in order after all slot cells. |
| `kind` | At most one of `GENERATOR`, `COROUTINE`, `ASYNC_GENERATOR`; `YIELD`, `SEND`, `RESUME` only in resumable code; resumable code has exactly one `RESUME`, before any other non-`MAKE_CELL` instruction after `ENTER`; `LOAD_NAME`, `STORE_NAME`, `DELETE_NAME`, `LOAD_LOCALS`, `IMPORT_STAR` only without `OPTIMIZED` (module and class bodies alike). |
| `delegate` | Every `SEND A, B, C` has `B == A-1`, `C == A` and is followed immediately by `YIELD A, A, DELEGATED`; every `YIELD …, DELEGATED` directly follows such a `SEND`; a `WIDE`-prefixed delegated `YIELD` is followed by `JMP` to its `SEND` (a narrow one resumes at its `SEND`, §1.5.10). |
| `merge` | `DICT_MERGE A, D` has `A >= 3` and a later `CALL_EX` with `B == A - 1`. |
| `children` | Every child unit verifies. |

### P6 — Disassembler: `src/disasm.rs`, `x2 --dump=bc`

```rust
pub fn disassemble(code: &CodeUnit) -> String;
```

Also owns the `bc` dump kind in `crates/cli/src/main.rs` (`x2 --dump=bc FILE` decodes,
parses, builds the symbol table, compiles and prints `disassemble`; a `SyntaxError` prints
`SyntaxError line=<n>` like the other dumps) and the `compiler` dependency in
`crates/cli/Cargo.toml`.

Format (ASCII only, `\n` line ends; units depth-first: the unit, then its children in
`children` order, separated by one blank line):

```text
code <qualname> name=<name> file=<filename> line=<first_line>
  flags=<names joined by | or 0> argcount=<n> posonly=<n> kwonly=<n> nlocals=<n> framesize=<n>
  slots: r0 <name>, r1 <name>, …                    (omitted when nlocals = 0)
  cells: U0 <name> slot r<s>, U1 <name> closure <i>  (omitted when empty)
  consts:                                            (omitted when empty)
    K<i> = <repr>
  sites: attr <names>; global <names>; call <C<i> kw=K<j> …>; item <n>; iter <T<i> for|async-for|yield-from …>[; field <attr site>, …]
  code:
  <pc:5> <line:5>  <MNEMONIC> <operands>[ [wide]]
  exceptions:                                        (omitted when empty)
    [<start>, <end>) -> <target> exc r<n>
  loops: <pc>, …                                     (omitted when empty)
```

- `field` (omitted when empty) lists, ascending, the attribute sites whose `JS_SET_PROP`
  defines a class field (`CreateDataPropertyOrThrow`) instead of assigning: on a cache miss
  the own property is defined over any accessor or read-only member of the receiver's class.
- Flag names: `OPTIMIZED NEWLOCALS VARARGS VARKEYWORDS NESTED GENERATOR COROUTINE
  ASYNC_GENERATOR FUTURE_ANNOTATIONS HAS_DOCSTRING METHOD`.
- `<line>` is the position table's line, `-` for 0.
- Operands in field order A, B, C (or A, D) then the X word, joined by `, `; `Unused` fields
  omitted. `Reg`/window: `r<n>`. `Const`: `K<i>`. `Name`: `N'<text>'`. `Cell`: `U<i> <name>`.
  Sites: attr and global `@<name>`, call `C<i>`, item `I<i>`, iter `T<i>`. `Imm`: the signed
  integer. `Count`: `#<n>`. `Jump`: `-> <target pc>`. Flags: `LOAD_BOOL` `0`/`1`;
  `MAKE_CELL` `0`/`KEEP`; `RESUME` `START`; `YIELD` `VALUE`/`DELEGATED`; `RAISE`
  `0`/`EXC`/`EXC|CAUSE`; `RERAISE` `0`; `ASSERT_FAIL` `0`/`NO_MESSAGE`; `LOAD_COMMON_CONST` the
  `CommonConst` name; `BR_CMP_*` `<CmpOp name>|IfTrue` or `|IfFalse`; `FORMAT_VALUE` X
  `NONE`/`STR`/`REPR`/`ASCII` plus `|HAS_SPEC`; `BUILD_INTERPOLATION` the conversion name. An
  X word that is not a jump is written ` +X <operand>` (` +C<i>`, ` +I<i>`, ` +T<i>` for sites).
- Constant reprs: Python `repr` for `None`, `True`, `False`, `Ellipsis`, ints, floats
  (CPython's shortest round-trip repr), complex, str, bytes, tuples (of the elements' reprs)
  and frozensets (`frozenset({…})`, insertion order); `<code <qualname>>`;
  `spec{<INPUTS|…>, base r<n>, cells <n>}`; `kwnames(<'a', 'b'>)`;
  `pattern{<n>, (<'a', …>)}`; `template(<'a', 'b'>)`; `intrinsic <Name>`.
- Tests: golden files for the Part 2 examples (Part 2 listings abbreviate constant reprs and
  headers; the golden files are the full format); round-trip property: every instruction
  line's mnemonic and operand count match the opcode table for random compiled code.
