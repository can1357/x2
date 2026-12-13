# JIT IR, snapshots, helper calls and the backend interface

Code: `crates/jit/src/ir/*` (this contract's §1–§6 and §8), the
encoders and targets (§7: arm64 and x86-64), the runtime (§5, §7.5).
Background: [jit.md](jit.md) (hot counters, recorder, exits, `J*` bytes),
`docs/design/jit-study.md` (LuaJIT anchors). Fixed decisions: INT is the 47-bit payload shifted left by 17; snapshot entries are 64 bits; traces are
rooted by a per-trace root range and freed only by a full flush (v1); entry is the C-ABI
trampoline `x2_jit_enter(th, base, mcode, kbase) -> u64`, every exit goes through one handler
that calls `x2_jit_exit(th, exit_state, trace, exitno) -> ExitResult`; pinned registers in traces
arm64 BASE=x19 TH=x20, x86-64 BASE=rbx TH=r12; `CALLG` at any inline depth (§5.5);
entry bytes `JLOOP = 0xe0`, `JENTER = 0xe1`.

## 1. Instruction format (`ir::IrIns`, `ir::IrRef`)

```rust
#[repr(C)] pub struct IrIns { pub op1: u16, pub op2: u16, pub t: IrType, pub o: u8, pub prev: u16 }
```

- 8 bytes, little-endian field order as written (`op1` at byte 0, `op2` at 2, `t` at 4, `o` at
  5, `prev` at 6). `o` is the opcode byte (`IrIns::op()` decodes it; payload slots are raw
  bits, `IrIns::to_bits`/`from_bits`).
- **References** `IrRef(u16)` are biased: `REF_BIAS = 0x8000`. Instructions grow upwards from
  `REF_BASE = 0x8000` (op `BASE`), `REF_TH = 0x8001` (op `TH`), first recorded instruction
  `REF_FIRST = 0x8002`. Constants grow downwards from `0x7fff`: fixed `REF_NONE = 0x7fff`,
  `REF_FALSE = 0x7ffe`, `REF_TRUE = 0x7ffd` (op `KPRI`), then interned constants. `r.is_const()`
  is `r.0 < REF_BIAS`. Literal operands (field ids, slot numbers, flags, call ids, modes) are
  also `< 0x8000`, so "max of the two operands" (CSE), "operand ≥ REF_BIAS" (DCE marking) and
  loop substitution work without consulting the operand mode.
- **Two-slot constants.** `KINT`, `KFLT`, `KOBJ`, `KPTR`, `KVAL`, `KI64` take two slots: the
  instruction slot at ref `r` and the 64-bit payload in the slot *below* it (`r - 1`, read as a
  raw `u64`). `KPRI` and `K32` take one slot (`K32` keeps its 32 bits in `op1 | op2 << 16`).
  Constants are interned: equal (op, type, payload) yields the same ref.
  The verifier marks instruction slots in a bitmap as it checks the constants. Operand and
  snapshot checks can then reject a payload or absent slot without rescanning the constants.
- **CSE chains.** `prev` links each instruction to the previous instruction with the same
  opcode (`chain[op]` heads the list), as LuaJIT. After assembly `prev` is reused as
  `r: u8` (low byte, register or marker) and `s: u8` (high byte, spill slot): `r` is `0..=63`
  a register (§7.1), `0x80` no register (`RID_NONE`), `0x81` sunk store/allocation
  (`RID_SINK`), `0x82` sunk allocation materialised by exits (`RID_SUNK`); `s` is `0` for no
  spill slot or `1..=511` (`ir::MAX_SPILL`; in the instruction word the register takes 7 bits,
  a marker `0x80 + n` kept as `0x40 + n`, and the slot the 9 above), the slot at `sp + 8*s` (sp = the trace's spill base, §7.3) (slot 0 is the exit stubs'
  scratch word, §7.3). Two values share a slot only when their lifetimes (definition to last
  use, a snapshot's use included) are disjoint: the backward allocator hands a value a slot
  freed at the definition of a later value only when that later definition comes after the
  value's last use (`Asm::recycled_spill`); a `PHI`, a constant, a loop invariant used in the
  body and an inherited `SLOAD` never give their slot up. `Asm::check_spills` verifies the
  disjointness of every assembled trace (`AsmError::SpillOverlap`).
- **Register mode.** `IrBuf::sink_tags` (set by the sink pass after it rewrote every `prev` to a
  register word, `RID_SINK` or `RID_NONE`) and `IrBuf::assembled` (set by the assembler when it
  starts; RENAMEs are appended at the end) put the buffer in register mode
  (`IrBuf::regsp_mode()`): `prev` is never a chain link, `cse` appends, constant interning scans,
  and dumps carry `@r/s` on every slot (header flags `asm`, `sink`).
- **Type byte** `t`: low 5 bits the type (§2), `0x20` MARK (scratch for passes), `0x40` PHI
  (operand of a PHI), `0x80` GUARD (the instruction can exit; it needs a snapshot, §5).
- Instruction numbers in dumps are `ref - REF_BIAS` (BASE is 0000); constants are `Knnn` with
  `nnn = REF_BIAS - ref` (`K001` = `REF_NONE`).

## 2. Types and machine representation (`ir::IrType`)

| # | Type | Python | Register contents | `BOX` → `Value` bits | `UNBOX` (guarded) from `Value` bits |
|---|---|---|---|---|---|
| 0 | `nil` | — (no result: guards, stores, LOOP) | — | — | — |
| 1 | `none` | `None` | constant only | `0xfff9_8000_0000_0000` | `bits == NONE` |
| 2 | `false` | `False` | constant only | `0xfff9_0000_0000_0000` | `bits == FALSE` |
| 3 | `true` | `True` | constant only | `0xfff9_0000_0000_0001` | `bits == TRUE` |
| 4 | `bool` | `bool` | 0 or 1 in a GPR | `TAG_BOOL \| b` | `bits >> 47 == 0x1fff2`; `b = bits & 1` |
| 5 | `int` | immediate `int` | **payload << 17** (i64) | `TAG_INT \| (x >>> 17)` | `bits >> 47 == 0x1fff1` (int only) or `(bits >> 47) - 0x1fff1 <=u 1` (int or bool, `ints` flag); `x = bits << 17` |
| 6 | `flt` | `float` | f64 in an FPR | identity (`fmov`/`movq`) | `bits <u 0xfff8_8000_0000_0000` (`Value::TAGGED_MIN`) |
| 7 | `str` | exact `str` | address | `TAG_STR \| p` | `bits >> 47 == 0x1fff9`; `p = bits & 0x7fff_ffff_ffff` |
| 8 | `list` | exact `list` | address | `TAG_LIST \| p` | tag17 `0x1fffa` |
| 9 | `dict` | exact `dict` | address | `TAG_DICT \| p` | tag17 `0x1fffb` |
| 10 | `tuple` | exact `tuple` | address | `TAG_TUPLE \| p` | tag17 `0x1fffc` |
| 11 | `bigint` | exact big `int` | address | `TAG_BIGINT \| p` | tag17 `0x1fffd` |
| 12 | `func` | exact function | address | `TAG_FUNC \| p` | tag17 `0x1fffe` |
| 13 | `obj` | any other heap object | address | `TAG_OBJ \| p` | tag17 `0x1fff8`; its type is a separate guard |
| 14 | `val` | unknown, passed through | `Value` bits | identity | — (no check) |
| 15 | `ptr` | raw address (stack, cache record, field) | address | not boxable | — |
| 16 | `i64` | raw signed 64-bit (lengths, indices, counts) | i64 | not boxable | — |
| 17 | `i32` / 18 `u32` / 19 `u16` / 20 `u8` | raw narrow fields | zero/sign-extended into 64 bits | not boxable | — |
| 21 | `f32` | — | binary32 in the low 32 bits of an FPR | not boxable | — |

Tag words (`abi::Value`, crates/abi/src/value.rs:91-131): `TAG(k) = 0xfff8_0000_0000_0000 |
k << 47`, `tag17 = bits >> 47 = 0x1fff0 + k`: `TAG_INT` (k 1) `0xfff8_8000_0000_0000`,
`TAG_BOOL` (2) `0xfff9_0000_0000_0000`, `NONE` (3) `0xfff9_8000_0000_0000`, specials (4)
`0xfffa_0000_0000_0000 | n` (`UNBOUND` n=0, `NO_SELF` 1, `MISSING` 2, `ERR` 3, `ELLIPSIS` 4,
`NOT_IMPLEMENTED` 5), `TAG_OBJ` (8) `0xfffc_0000_0000_0000`, `TAG_STR` (9)
`0xfffc_8000_0000_0000`, `TAG_LIST` (10) `0xfffd_0000_0000_0000`, `TAG_DICT` (11)
`0xfffd_8000_0000_0000`, `TAG_TUPLE` (12) `0xfffe_0000_0000_0000`, `TAG_BIGINT` (13)
`0xfffe_8000_0000_0000`, `TAG_FUNC` (14) `0xffff_0000_0000_0000`.

Rules:

- **int.** `x = payload << 17` is `Value::shifted_int`, so `ADD/SUB` overflow is the CPU's
  signed-overflow flag (`adds; b.vs`, `add; jo`) and compares are plain signed compares;
  `BAND/BOR/BXOR` work unchanged (low 17 bits stay zero); `BNOT` is `x ^ 0xffff_ffff_fffe_0000`;
  `MUL` is `x * (y >> 17)` with a 64×64 overflow check; a raw index is `x >> 17` (arithmetic).
  On x86-64 a checked left shift by a constant from 1 through 30 can use `imul` by the
  positive power of two and branch on overflow; an in-place one-bit shift uses `shl; jo`.
  A bool unboxed as int (`ints` flag) gives `b << 17`, exactly `Value::shifted_int` of the bool.
  Every signed 47-bit payload converts to f64 exactly. On arm64, `scvtf dD, xN, #17` converts
  the shifted `int` directly; a raw `i64` uses unscaled `scvtf`. An int `ADD`/`SUB` (checked
  too) whose operand is an unguarded `CONV` to `int` that nothing else reads takes the raw
  value as a shifted register (`adds xD, xA, xB, lsl #17`); with a deferred snapshot only when
  that snapshot does not restore the `CONV` and the raw value gets a register of its own, so
  the exit's undo subtracts `xB, lsl #17` from the result.
- **flt and NaN payloads (audited).** A `Value` is a float iff `bits <u TAGGED_MIN =
  0xfff8_8000_0000_0000`; the tagged range is exactly the negative quiet NaNs whose payload
  (mantissa bits 0–50) is ≥ 2^47. `Value::from_f64` maps every NaN to `0x7ff8_0000_0000_0000
  | sign` (payload 0), so every float `Value` is a non-NaN or ±quiet NaN with payload 0
  (V5). **An IR `flt` may hold any NaN**; canonicalisation is deferred from producers to the
  consumers that box or expose bits. Payloads enter only through raw memory loads: a `flt
  XLOAD` of raw binary64 memory (such as a `Float64Array` element) and `F32UNPACK` (widened
  binary32 bits) keep the bits they read. IEEE ops propagate an operand's NaN (quieted, payload
  kept) and otherwise generate the default NaN, `0x7ff8_0000_0000_0000` on arm64 and the
  "indefinite" `0xfff8_0000_0000_0000` on x86-64 (both canonical); `NEG`/`ABS` only change the
  sign; `CONV int→flt` never yields NaN; `MIN/MAX` and `SELECT` select an operand (§3.3); a
  helper's exact `flt` result may pass an argument's NaN through, while `c_result` canonicalizes
  a C `double`/`float` (§6.3). Everything else (unboxing, `Value`-memory loads, `KFLT`) is
  canonical (V5). `ir::nan::Payloads` follows this to find the `flt`s that may hold a payload.
  **Every consumer that turns a `flt` into a `Value` canonicalizes** such a `flt` (and only
  such a one): `BOX`, `FSTORE`/`ASTORE`/`ISTORE` (always `Value` memory), `Val` helper
  arguments, `NEWDICT` pairs, frame slots written for `CALLG` and links, and `F32PACK`
  (binary32 bits every tier rounds from a boxed float). Exits, fast exit blocks, a side trace's
  head (parent values and delayed stores) and sunk objects box every `flt` with the
  `from_f64` rule. An `XSTORE` of a `flt` writes raw binary64 bits, payload included (NaN bits
  in a typed array are implementation-defined in JS); a store of a float into `Value` memory
  through `XSTORE` passes a `val` (the recorder `BOX`es it). `F64`/`F32` helper arguments are
  raw IEEE values. So reading arbitrary bytes as a tagged `Value` is never possible, and every
  boxed float matches the interpreter's; with two NaN operands of different signs the
  propagated sign may differ from the interpreter's (the host decides: a signaling operand
  takes precedence on arm64, x86-64 takes the first source of operands the backend may swap
  for a commutative operation, and the interpreter's compiled arithmetic may commute too), and
  so may that of an `f32` operation narrowed from `FPMATH f32` (§3.2), whose raw binary32
  operands were not quieted by widening. Debug builds check the rule per trace: `verify::verify_flt_uses` gives every use of
  a `flt` a kind (numeric, canonical, raw: `ir::nan::uses`), and the assembler checks that each
  canonical use of a `flt` that may hold a payload asked `Asm::boxes_payload`.
  The reference interpreter applies the `from_f64` rule to every `flt` result (one of the
  allowed NaN choices); the sign of a generated NaN is the host ISA's, as in the interpreter
  itself.
  On arm64 an unassigned integer-to-double argument of an all-FP native call
  may convert straight from its live GPR into the ABI argument register. A
  pre-roll conversion is not recomputed in the body. Repeated out-of-range
  native call targets can share a PC-relative address literal; nearer targets
  still use `bl`.

- **Heap kinds** hold the 47-bit address (16-byte aligned, below 2^47); `obj` says nothing
  about the type. Unboxing a heap kind is a tag compare plus `and` with `PAYLOAD_MASK`.
- **val** is never guarded: values the trace only moves (stores, returns, call arguments,
  identity compares) stay boxed.
- Stores into `Value` memory (slots, `Value` fields, items) box the operand by its IR type;
  stores into raw fields store the raw bits.

### 2.1 Python ints beyond the immediate range

Three tiers. Rule: **`int` is always immediate**, so every FOLD, CSE, narrowing, bounds-check
and memory rule that reads `int` operands stays sound without change.

1. **`int`**: the immediate (shifted, 47-bit payload). Overflow guards (`ADDOV`…) exit when
   a result leaves the range.
2. **`i64` as a wide int**: the Python int with that value, unshifted, in a full 64-bit
   register. It is the same IR type as raw `i64` lengths and indices. There is no new type, and
   none is needed: a raw count never flows into an arithmetic result a slot holds.
   - Arithmetic: `ADDOV SUBOV MULOV FLOORDIV MOD PSHL PSAR` with result and operands `i64`. Each
     guards against leaving the signed 64-bit range (or a zero divisor or negative count) with
     Python semantics: floor division, the modulo's sign follows the divisor, `MIN % -1 == 0`,
     and `MIN // -1` fails.
   - Bitwise `BAND BOR BXOR BNOT` and compares `LT…UGT EQ NE` already take `i64`.
   - Widening: `CONV int.i64` (no guard). Narrowing: `CONV i64.int` (guard: fails outside the
     immediate range).
   - **Recorder rule (lowering and slot map):** an int operation whose result
     at record time leaves the immediate range but fits 64 bits is recorded on `i64`: the
     operands are widened. Later operations with wide operands stay wide unless the result is
     bounded by an immediate divisor (`%`) or a nonnegative immediate mask (`&`). These results
     and consumers that need an immediate use `CONV i64.int`, which guards the immediate range.
     A wide value stored into
     `Value` memory or passed as a `val` argument is boxed by the helper `box_wide(th, i64) ->
     val`. That helper is `ALLOC` (`CALLA`) and returns an immediate int, or a new big int
     outside the immediate range. Never use `BOX`, which does not take `i64`.
   - **Snapshots:** an entry may have type `i64` (verifier). The exit restores it as a Python
     int: an immediate when in range, else a fresh big int. Runtime: `BoxType::Wide` in
     `asm::snap` and the allocating restore in `exit::restore`, which runs
     after every other entry like sunk materialisation. The reference interpreter reports such
     an entry as `SlotValue { big: true, bits: raw }`.
   - **`CALLG` snapshots never hold an `i64`** (verifier): box first with `box_wide`, since the
     step writes the frame back as `Value`s. On closing a loop containing a `CALLG`, box wide
     backedge slots before unrolling: its copied step inherits unchanged slots from the backedge.
3. **`val` fallback for ints beyond 64 bits**: the operator's helper `bigint::INT_*(th, a, b)
   -> val` (`+ - * // % << >> & ^ |`), else `num_arith(th, a, b, op) -> val` (true division,
   powers), all `ALLOC RAISE`, on boxed operands. A product or `x ** 2` whose only use is the
   next instruction's `%` records one `int_mulmod(th, a, b, m)` instead, replaying at the
   product on `MISSING`. `UNBOX int` (guarded) narrows back when an immediate is needed.
   `UNBOX` of a constant big int folds to a failing guard, never to garbage.

**Inline heap integers.** A guarded `bigint` with `hdr.aux == 0` contains a signed i128
in `int.low` and `int.high`. Exact integer comparisons can read the words without changing
the source slot or its identity. Signed-word compares guard that each high word is the sign
of its low word. General inline compares use the signed high words, breaking ties with an
unsigned low-word comparison.

The recorder also computes checked two-word sums/differences, bitwise results and products
of signed or unsigned machine words. A logical right shift of a nonnegative machine word
guards the high word and the count. Each result is either a guarded immediate or a fresh
`NEWBIGINT bigint` with raw stores (forwardable to subsequent consumers, sinkable at exits).
The guards keep every immediate-range integer in its canonical representation. A positive
unsigned product beyond i128::MAX has the same low/high payload bytes as the unsigned 128-bit
product but `hdr.aux = 2`, the two-limb positive magnitude form. No other magnitude or
external representation may be manufactured by the trace. A mask of `2**64-1` may use the
low word of either representation (`aux & !2 == 0`); it cannot read a negative magnitude
or an owned external integer this way. Exits restore the exact producer, including the high
word and representation, even when only the low word matters to the trace.

**Fused big-int regions** (`opt::bigfuse`, `objects::int::fused`, `jit::bigfuse`). On a
complete recording, before the pairwise big-int fusions below, DCE and the loop optimisation,
runs of two or more exact-int operations are replaced by one call that walks the limbs once:
Python `bigint::INT_{AND,OR,XOR,ADD,SUB}` and `INT_LSHIFT` by a constant `1..=63` (each a
call, its `ERRCHK` and its `UNBOUND` guard), and JavaScript `bigint::{ADD,SUB}` and
`JS_BIGINT_BINARY` `&`, `|`, `^`, and `<<` by a constant `1n..=63n` (a call and its `ERRCHK`).
Everything between them must have no effect (guards, loads, address and pure arithmetic,
`CARG`, `NOP`), no snapshot from the one covering the first call to the one covering the last
guard may carry flags, and an instruction there may not read an operation's result. A run
takes at most 6 operands (`~x` is `x ^ -1`; Python immediate constants ride in the region),
32 operations and 8 outputs; longer runs split. The outputs are the results that code or a
snapshot after the run reads; the others are never materialised. A Python output that only
snapshots read may then sink (virtual outputs, below). A trace that closes as a
loop fuses any such run; any other trace (a side trace, a stop or return tail) runs it once
per entry with fresh outputs, so one of its operations must have seen a value of at least
1024 bits while recording (`Recorder::int_widths`).

The call `INT_FUSEDn(v0 … vn-1, site)` sits at the last guard's place, then `NE call, null`,
then one volatile `XLOAD VALUE` per output of the result block. Every snapshot of the run is
redirected to the first one (`IrBuf::replay_snapshot_ranges`), so the call's guard, and any
guard inside the run, resumes the interpreter before the first operation with nothing done.
The call returns null for an operand that is not an exact int (bool, subclass, float, any
other object: the interpreter's operators then decide, with CPython's results, exceptions and
messages), while allocation observers are on (`Heap::alloc_observed`), and on an allocation
error. Operands of either sign and any width are taken: the limb loop computes every node in
two's complement over enough limbs for the widest value plus a sign bit (negative operands are
copied negated; results are converted back), and an arbitrary-precision operand or a result
beyond `INLINE_LIMBS` falls back to the interpreter's kernels one operation at a time (Python;
JavaScript replays). Operands that all fit an i128, with every value of the region within it,
are computed on i128s. A limb-loop output is a
fresh (or donated) inline magnitude, never one of the operands; a value that ends up within
two limbs is an immediate or, once the loop has written its slot, that slot rewritten in
place to the small heap form, so nothing after the first write into a donated slot can fail
(and ask for a replay that would read it). The kernels may hand an operand back (`x & x`),
so the site records which outputs of its last run it made for itself, with their slot sizes
(`fused::State`), and only those may be donated. The limb loop is one call of the kernel
generated for the region's shape on AArch64 (`jit::bigfuse`), or of the portable executor
on x86-64 and when no kernel is available. An operand shorter than the loop switches to
its sign extension inside that call.

*Virtual outputs.* A Python region's output load (`XLOAD (ADD call 8o)`, `opt::bigfuse::
output_load`) that nothing but snapshots and its own `PHI` reads sinks like an allocation
without stores (`opt::sink`, §5.6): typically a named local that the next iteration overwrites
before reading it, whose value only an exit can show. The exit computes it again from the
region's operands: the sink pass keeps those real, the assembler gives them locations at
every exit that restores the output (`asm::snap`), and the exit runs a site handing back the
region's sunk outputs (`FusedSite::exit`, never run by the trace; `SunkKind::FusedInt`,
`exit::materialise_fused`, the interpreter's kernels node by node if it declines), once per
exit for all the outputs of one run. An exit before the body's copy of the region restores
the previous iteration's outputs from the previous iteration's operands: the loop
optimisation carries the operands of every output load of the loop snapshot that no code
reads (pre-roll or body) as loop-carried values (`opt::bigfuse::carried_inputs`), and the
sink pass sinks the pre-roll and body loads of a `PHI` only together, when they load the same
output of the same site and each pair of operands is equal or joined by a `PHI`
(`outputs_correspond`); otherwise both stay real. Only values code reads are written: after
sinking, `opt::bigfuse::drop_sunk_outputs` replaces each site with a sunk load by one
handing back only the outputs some load still reads (at least one; the remaining loads are
renumbered, a sunk one keeps its planned offset, which `FusedSite::planned` maps to its
node). Every exit, frame introspection after it (`f_locals`, `locals()`, tracebacks,
generator frames, a tracer turned on mid-loop) and every side trace started there see exactly
the interpreter's values; a frame that a `CALLG` or a running generator image makes real
never holds a sunk value (§5.6).

The limb loop reads every input limb `j` before it writes any output limb `j`, so an output
may overwrite an operand in place. After the loop optimisation, pairing and sinking,
`opt::bigfuse::donate` lets the loop body's copy `F'` of a region write output `o` into the
storage of a previous value of that output, by tagging its site constant and setting a bit of
`FusedSite::donate` or `donate2`. Take the pre-roll copy's output `p` and the body copy's `b`
joined by `PHI p b`; `b` is read by nothing but that `PHI`. An exit *reads* a value when its
snapshot restores it or computes a sunk output from it (directly or inside another sunk
object).
- `donate` (the value the region handed back as output `o` the iteration before,
  `fused::State::out`): `p` is read by nothing but that `PHI`, the `CARG`s of `F'`'s own argument
  chain (each feeding only the next), for JavaScript also the chains of the body's regions
  before `F'` (a JavaScript run never hands an operand back), and inspections before `F'`
  that keep nothing (guards, loads, address and pure operations whose users are the same: a
  JavaScript loop's `UNBOX` and type guard on its carried BigInts). Any other use, such as a
  store helper's argument (`dict_set`, `set.add`, `list.insert`) or another `PHI`, is an
  escape. No exit through a guard after `F'`'s guard reads `p`.
- `donate2` (the value handed back two iterations before, `fused::State::prev_out`): when the
  previous iteration's virtual outputs need `p` as `F'`'s operand `k` until `F'` succeeds,
  the loop carries `F`'s operand `k`, `q`, as `PHI q p`, so in iteration `i >= 2` `q` holds the
  value the run before last handed back as output `o`. `p` is read by nothing but the two
  `PHI`s, `F'`'s chain and such inspections; `q` by nothing but its `PHI`, `F`'s chain and
  inspections before `LOOP`; no exit through a guard after `F'`'s guard reads `q`. The site
  forgets that generation on every untagged (pre-roll) run, so the first body run, where `q`
  is `F`'s own operand (a frame value), never takes it, and `fused::run` also refuses a value
  that is one of the operands or of the last run's results.
The trace need not hold the donated value until `F'`: every trace (retired ones too) reports
its sites' held outputs of both generations to the collector at every collection
(`Trace::report_fused`). The trace must hold exactly one copy of the region on each side of
`LOOP` and no instruction that runs guest code (`CALLG`, a helper with `Effects::PYTHON`), so
nothing else runs the region between iterations; side traces and entries reach the body only
through the pre-roll, which never donates. A region declining (null) writes nothing.

Exact integer powers and true division of wide integers also use `num_arith`. In particular,
true division rounds the exact ratio, not the quotient of two independently rounded operands.

Fold soundness (audited against `opt/fold.rs`):
- Constant folding of `ADDOV…MOD` and `PSHL/PSAR` matches `KINT`/`KI64` operand patterns
  keyed to `int` (`(…, KINT, KINT)`, `(PSHL|PSAR, KINT, KI64)`). An `i64` `ADDOV` has `KI64`
  operands and folds nothing. Folding `KI64` pairs would need a `wide` kfold with the
  semantics above.
- `simplify_addsub_k` and `simplify_mul_k` match a `KINT` operand and so never fire on `i64`.
  `simplify_floordiv_k` and `simplify_mod_k` match `KINT` and `KI64` divisors: 0 fails, 1 is
  the identity (`//`) or 0 (`%`, also for -1), `x // -1` is `NEG x` on `int` only, and a power
  of two from 2 up gives `PSAR x, log2 k` (`//`, same floor rounding; its count guard never
  fails) or the unguarded `BAND x, k - 1` (`%`: the low bits are the floor remainder for
  either sign; on a shifted `int` the mask is shifted too). `sub_self` (`x - x → 0`) emits a constant of the
  instruction's type, which is right for `i64` too. `comm_swap` is type-free.
- `opt::narrow` only touches `int` with `KINT` steps. `opt::mem` treats `i64` as a raw
  scalar, so barriers are not needed, and the verifier forbids an `i64` into `Value` memory.

### 2.2 JavaScript BigInts

Word-sized `BigInt`s are `obj` values guarded on their JS primitive type. `hdr.aux == 0`
proves the inline representation; `int.high` must equal the sign extension of `int.low`.
Operations use checked `i64` IR. The recorder guards the sign assumptions needed for truncating
division and remainder. `NEWBIGINT` and its two raw payload stores preserve the JS type at
escapes; the stores forward to subsequent unboxing and sink with their allocation when only
exits need the object. A slow or sunk allocation starts as zero and uses the same payload
stores as the inline unreleased-heap allocation. Wider values use typed integer helpers,
not `CALLG`; helpers retain exact comparisons between `BigInt` and Number.
A remainder by an observed word-sized power of two can guard the divisor's value
and mask the dividend's magnitude, restoring its sign. A staged literal is as
constant as a `K` operand. A successful BigInt arithmetic helper already proves
the class of its result; a consuming helper need not check it again.
An inline-limb product (including a square) consumed only by a remainder may
keep its digits on the native stack. Fusion guards against allocation observers.
A change of operand representation, zero divisor, or allocation failure retries
at the product, as does a changed type in an intervening divisor cell load.
`BigInt(x)` of a `BigInt` is `x`; of an int, or of a float guarded integral and in the
immediate range (`CONV flt→int`), it is a `NEWBIGINT` of the value. Any other argument
leaves the trace at the call, which throws its `RangeError` or converts a wider value.
A method load on a `BigInt` guards its exact BigInt type and finds the method along
`BigInt.prototype`'s chain like a string's along `String.prototype`'s (a BigInt has no own
properties; `Object(1n)` has another type). `BigInt.prototype.toString` is a leaf
(`ALLOCATES | THROWS`, a Number radix): power-of-two radixes print the limbs directly.

For a BigInt sign comparison whose two arms produce `r` for nonnegative `r` or
`r + b` otherwise, a single conditional-add helper can replace the outcome
guard and the selected arm. Both operands have JS BigInt guards; both arms must
write the same register and reach the same continuation or immediately return
that register. The helper returns `r` without allocating on the keep arm. A
type change or failed allocation retries at the comparison, not at an arm the
interpreter may not take.

On a completed trace, `MUL`/`SQUARE` → `MOD` → `ADD_IF_NEGATIVE` on the
same divisor may fuse even across inlined calls, if both intermediate numbers
have no other SSA uses. Every guard while either temporary is still in a
snapshot replays from the product; a store, poll, other allocation or call in
that region prevents fusion. Wider operands and negative divisors use the original
arithmetic; allocation observation and any error retry at the product. No
partially materialized number is passed to a callee or exposed on deoptimization.

### JavaScript `new` with `arguments`, and `Reflect.get` misses

A fixed-formal JS class constructor may also bind `arguments`: it receives the real,
fresh unmapped object with every supplied argument (no receiver or filled defaults).
Traces bind zero through three explicit arguments directly and keep the object in the
constructor frame's hidden parameter slot on exit. A two-argument `Reflect.get` can use
the ordinary dictionary/property-chain guards on a miss, but cannot bypass lazy globals,
accessors or proxy traps.

An inlined JS callee with `JS_ARGC` gets the call's explicit argument count as a constant in
its hidden parameter slot; one with a rest parameter (`VARARGS`) gets a sinkable `NEWLIST` of
the excess arguments (read before a method call's `this` shift), so a rest array that does
not escape is never allocated. Direct trace calls bind both through `Param::JsRest` and the
count. A traced `new` writes a constant count and declines a rest-parameter constructor.

## 3. Opcodes (`ir::IrOp`, generated by `for_each_irop!`)

Operand modes: `ref` (IR ref), `lit` (literal < 0x8000), `cst` (constant payload, K ops only),
`—` (must be 0). Class: **G** guard compare (result nil, always GUARD, CSE-able), **N** pure
(CSE, DCE), **R** address (pure, CSE), **L** load (CSE subject to forwarding; killed by
aliasing stores and by `CALLS/CALLG`), **S** store / side effect (never CSE or DCE), **A**
allocation (never CSE; DCE or sink when unused), **K** constant, **X** structural. Flags:
**C** commutative, **W** guard bit allowed (the instruction exits on failure when GUARD is
set), **M** guard bit mandatory.

### 3.1 Table

| # | Op | op1 | op2 | Class/flags | Result type | Semantics |
|---|---|---|---|---|---|---|
| 0 | `LT` | ref | ref | G M | nil | guard `a < b` (int/i64 signed, flt ordered) |
| 1 | `GE` | ref | ref | G M | nil | `a >= b` |
| 2 | `LE` | ref | ref | G M | nil | `a <= b` |
| 3 | `GT` | ref | ref | G M | nil | `a > b` |
| 4 | `ULT` | ref | ref | G M | nil | int/i64/ptr: unsigned `<`; flt: `!(a >= b)` (unordered or less) |
| 5 | `UGE` | ref | ref | G M | nil | unsigned `>=`; flt `!(a < b)` |
| 6 | `ULE` | ref | ref | G M | nil | unsigned `<=`; flt `!(a > b)` |
| 7 | `UGT` | ref | ref | G M | nil | unsigned `>`; flt `!(a <= b)` |
| 8 | `EQ` | ref | ref | G M C | nil | bit equality (int, raw, heap, val); flt IEEE `==` |
| 9 | `NE` | ref | ref | G M C | nil | negation of `EQ` |
| 10 | `ABC` | ref | ref | G M | nil | bounds: `op2 <u op1` (op1 length i64, op2 index i64) |
| 11 | `ERRCHK` | ref | — | G M | nil | `op1 != Value::ERR`; failing exits with the helper's exception pending (§5.4) |
| 12 | `POLL` | — | — | G M | nil | `th.poll & Thread::TRACE_POLL_BITS == 0` (8-bit volatile load of the low byte at `Thread+16`; jit.md §10.5 "Determinism") |
| 13 | `NOP` | — | — | X | nil | nothing |
| 14 | `BASE` | lit | lit | X | ptr | the loop frame's BASE (pinned); op1 parent trace, op2 parent exit (0 for roots) |
| 15 | `TH` | — | — | X | ptr | the running `*mut Thread` (pinned) |
| 16 | `LOOP` | — | — | X M | nil | separates the pre-roll from the loop body (it carries the loop snapshot) |
| 17 | `PHI` | ref | ref | X | op1's type | at the back edge the value of op1 (defined before `LOOP`) becomes op2's (defined after); even a width-preserving round trip through `i32` or `u32` must retain a live, distinct back-edge definition when widened |
| 18 | `USE` | ref | — | S | nil | keeps op1 alive (an allocation: neither DCE nor sinking removes it, §5.6) |
| 19 | `RENAME` | ref | lit | X | nil | assembler only: op1 lives in register `r` up to snapshot op2 |
| 20 | `KPRI` | — | — | K | none/false/true | the three fixed constants |
| 21 | `K32` | cst | cst | K | i32/u32/u16/u8 | 32-bit raw constant |
| 22 | `KINT` | — | — | K (2 slots) | int | payload slot: the Python int value (unshifted i64) |
| 23 | `KFLT` | — | — | K (2) | flt | payload: f64 bits (canonical) |
| 24 | `KOBJ` | — | — | K (2) | a heap kind | payload: object address; rooted by the trace |
| 25 | `KPTR` | — | — | K (2) | ptr | payload: non-GC address |
| 26 | `KVAL` | — | — | K (2) | val | payload: `Value` bits (specials, any boxed constant) |
| 27 | `KI64` | — | — | K (2) | i64 | payload: raw i64 |
| 28 | `ADD` | ref | ref | N C | int (proven no overflow), flt, f32, i64, ptr | `a + b` (ptr + i64 bytes) |
| 29 | `SUB` | ref | ref | N | as ADD | `a - b` |
| 30 | `MUL` | ref | ref | N C | int (proven no overflow), flt, f32, i64 | `a * b`; on `int`, multiply one shifted operand by the other's unshifted payload |
| 31 | `DIV` | ref | ref | N | flt, f32 | IEEE `a / b` (the recorder guards `b != 0.0` first) |
| 32 | `NEG` | ref | — | N W | flt, i64; int (M) | `-a`; int fails on `-INT_MIN` |
| 33 | `ABS` | ref | — | N W | flt; int (M) | `abs(a)`; int fails on `INT_MIN` |
| 34 | `MIN` | ref | ref | N | int, flt, i64 | `b < a ? b : a` (Python `min(a, b)`: first wins ties and NaN-vs-number orders) |
| 35 | `MAX` | ref | ref | N | int, flt, i64 | `b > a ? b : a` (Python `max(a, b)`) |
| 36 | `FPMATH` | ref | lit | N | flt | `FPM_FLOOR 0`, `FPM_CEIL 1`, `FPM_TRUNC 2`, `FPM_SQRT 3` (recorder guards domain), `FPM_F32 4` (round to the nearest binary32, ties to even, and widen back: `F32UNPACK (F32PACK x)` folds to it; a NaN stays a NaN with its sign); on `f32` only `FPM_SQRT` |
| 37 | `ADDOV` | ref | ref | N C M | int, i64 | `a + b`; fails on leaving the type's range (47-bit payload for `int`, 64-bit for `i64`, §2.1) |
| 38 | `SUBOV` | ref | ref | N M | int, i64 | `a - b`, as ADDOV |
| 39 | `MULOV` | ref | ref | N C M | int, i64 | `a * b`, as ADDOV |
| 40 | `FLOORDIV` | ref | ref | N M | int, i64 | Python `a // b`; fails on `b == 0` and on `MIN // -1` |
| 41 | `MOD` | ref | ref | N M | int, i64 | Python `a % b` (sign of `b`); fails on `b == 0` |
| 42 | `BAND` | ref | ref | N C | int, i64, u32… | `a & b` |
| 43 | `BOR` | ref | ref | N C | as BAND | `a \| b` |
| 44 | `BXOR` | ref | ref | N C | as BAND | `a ^ b` |
| 45 | `BNOT` | ref | — | N | int, i64 | `~a` |
| 46 | `BSHL` | ref | ref | N | i64, ptr | raw `a << (b & 63)` |
| 47 | `BSHR` | ref | ref | N | i64 | raw logical `a >> (b & 63)` |
| 48 | `BSAR` | ref | ref | N | i64 | raw arithmetic `a >> (b & 63)` |
| 49 | `PSHL` | ref | ref | N M | int, i64 | Python `a << b` (b: i64); fails on `b < 0` and on leaving the type's range |
| 50 | `PSAR` | ref | ref | N M | int, i64 | Python `a >> b` (b: i64, ≥ 64 saturates); fails on `b < 0` |
| 51 | `CONV` | ref | lit | N W | dst type | op2 = `src_type \| dst_type << 5` (§3.2) |
| 52 | `BOX` | ref | — | N | val | §2 boxing by op1's type |
| 53 | `UNBOX` | ref | lit | N W | target type | op1 val; guarded: tag check then unbox; op2 `1` = `ints` (accept bool as int) |
| 54 | `FREF` | ref | lit | R | ptr | address of field op2 (§4) of object op1 |
| 55 | `AREF` | ref | ref | R | ptr | `op1 + 8 * op2` (op1 ptr to the first item, op2 i64 index) |
| 56 | `IREF` | ref | lit | R | ptr | address of instance inline value op2: `op1 + 16 + 8*op2` |
| 57 | `SLOAD` | lit | lit | L W | any value type | slot op1 (relative to the loop BASE) with flags op2 (§3.4); guarded = tag check + unbox |
| 58 | `FLOAD` | ref | lit | L W | field type | field op2 of object op1 (`Value` fields may be typed+guarded like SLOAD) |
| 59 | `ALOAD` | ref | — | L W | value type | the `Value` at AREF op1 |
| 60 | `ILOAD` | ref | — | L W | value type | the `Value` at IREF op1 |
| 61 | `XLOAD` | ref | lit | L W | any | raw memory at ptr op1; op2 width/kind (§3.4) |
| 62 | `FSTORE` | ref | ref | S | nil | store op2 into FREF op1 (boxed for `Value` fields) |
| 63 | `ASTORE` | ref | ref | S | nil | store op2 (boxed) at AREF op1 |
| 64 | `ISTORE` | ref | ref | S | nil | store op2 (boxed) at IREF op1 |
| 65 | `XSTORE` | ref | ref | S | nil | raw store at ptr op1 (width from op2's type; a `flt` is raw binary64, §2) |
| 66 | `OBAR` | ref | — | S | nil | write barrier on owner op1 (`ldrb [p+8]; tbnz #0` → helper) |
| 67 | `NEWTUPLE` | lit | — | A | tuple | guard: new exact tuple of op1 items (items set by ASTOREs, sinkable); fails when the allocation fails (§6.2) |
| 68 | `NEWLIST` | lit | — | A | list | guard: new exact list, op1 items (§6.2) |
| 69 | `NEWOBJ` | ref | lit | A | obj | guard: instance of type op1 (KOBJ) with op2 inline slots (§6.2) |
| 70 | `CARG` | ref | ref | N | nil | argument list cell: (previous args, next arg) |
| 71 | `CALLN` | ref | lit | N | per CallInfo | pure helper call; op1 args (CARG chain, single ref, or 0), op2 call id |
| 72 | `CALLL` | ref | lit | L | per CallInfo | helper that only reads memory |
| 73 | `CALLA` | ref | lit | A | per CallInfo | helper that allocates (publishes pc/base, §6) |
| 74 | `CALLS` | ref | lit | S | per CallInfo | helper with stores or Python (numeric-loop traces: no Python) |
| 75 | `CALLG` | ref | lit | S | nil | run one interpreter instruction (op1 `K32` word offset of its pc in the snapshot's innermost frame; op2 0 in the loop frame, inside inlined frames the distance in words to where the recorded step went on); writes back the current snapshot first (§5.5) |
| 76 | `NEWITER` | ref | lit | A M | obj | guard: new exact iterator over list/tuple op1 at index 0 (op2: 0 list, 1 tuple), or an exhausted `range_iterator` of step 1 (op2 2, op1 the `KOBJ` of the `range_iterator` type; the stores after it set `rangeit.current` and `rangeit.remaining`, ADR 0161); sinkable, §5.6; unsunk: the `new_iter` helper (on the sequence, or on the type for kind 2) + `NE MISSING`, §6.2 |
| 79 | `ABAR` | ref | ref | S | nil | indexed write barrier on exact list/dict op1; op2 is an `i64` physical entry index, or `CARG(index, boxed_value)` to skip immediates. Dict subclasses tagged `obj` use the whole-owner `OBAR`. |
| 80 | `DPROBE` | ref | ref | L M | i64 | identity probe of dict entries op1; op2 chains indices, boxed key, hash, mask and layout; guards a hit (entry index or bucket) or absence (EMPTY; §3.6) |
| 81 | `NEWFUNC` | ref | — | A M | func | guard: a new function object, `make_function` with the five arguments of the `CARG` chain op1 (code `KOBJ`, spec `i64`, parent `func`/`val`, window `w0`, `w1`); sinkable (§5.6): only snapshots and the loads `opt::mem` forwards (`func.code` is the code's address, `func.entry` its words once prepared, `func.globals`/`func.builtins` the parent's) may use it; its arguments stay real values, which an exit materialising it passes to `make_function` (`SunkKind::Function`). Unsunk: the `new_function` helper (`MISSING` with no exception pending on allocation failure) |
| 82 | `MULERR` | ref | ref | N C | flt | the rounding error of the `flt` product `a * b`, exactly: `fma(a, b, -(a * b))` (finite whenever the product neither overflows nor is subnormal). Emitted only when `target::fused_multiply()` holds: x86-64 assembles `movaps d, a; mulsd d, b; vfmsub231sd d, a, b` and needs FMA3 (`AsmError::Unsupported` without), AArch64 `fmul d, a, b; fnmsub d, a, b, d`; both operands stay in registers other than the destination |
| 83 | `FSQRT2` | ref | ref | N | flt | the square roots of the `flt` values a and b in one packed operation (§5.11): the result is `sqrt(a)`; `sqrt(b)` is the result of the `FHI` right after it. x86-64: `movaps d, a; unpcklpd d, b; sqrtpd d, d`; AArch64: `fmov d, a; mov vd.d[1], vb.d[0]; fsqrt vd.2d, vd.2d` |
| 84 | `FDIV2` | ref | ref | N | flt | the quotients of two pairs of `flt` values in one packed operation (§5.11): op1 `CARG n1 n2` the dividends, op2 `CARG d1 d2` the divisors (the `CARG`s emit no code). The result is `n1 / d1`; `n2 / d2` is the result of the `FHI` right after it. x86-64: the dividends packed into the destination, the divisors into the scratch `xmm15`, `divpd`; AArch64: the divisors in a scratch register, `fdiv vd.2d, vd.2d, vt.2d` |
| 85 | `FHI` | ref | — | N | flt | the second result of the paired operation op1 (`FSQRT2`, `FDIV2`), which must be the instruction right before it (its register still holds both lanes; nothing else ever does: a spill, a snapshot and every other instruction see only the scalar results). x86-64: `pshufd d, p, 0xee` (SSE2; copies the high double without reading the old destination); AArch64: `mov dd, vp.d[1]` |
| 86 | `LREV` | ref | ref | S | nil | reverse the boxed list items in `[ptr a, ptr b)` with an integer swap loop; an empty or inverted range is a no-op. The recorder guards both bounds and emits the owner's write barrier. |
| 87 | `UMULH` | ref | ref | N C | i64 | high half of the 128-bit product of the two unsigned operand bit patterns |
| 88 | `NEWDICT` | ref | lit | A M | dict | exact dict from op2 ordered constant-string key/value pairs in the op1 argument chain; sinkable |
| 89 | `NEWMETHOD` | ref | ref | A M | obj | exact Python method binding function constant op1 to receiver op2; exits can materialise the wrapper and restore its receiver |
| 90 | `NEWCOMPACTDICT` | ref | lit | A M | dict | Exact dict with op2 inline values and a frozen key template in op1. Allocation and stores may sink; exits rebuild a fresh dict with the original keys and latest values. |
| 91 | `NEWBIGINT` | ref | — | A M | obj, bigint | Zero-valued inline integer of type op1 (`KOBJ`): JS primitive (`obj`) or exact Python heap int (`bigint`). `int.low`, `int.high` and, for unsigned Python products, `hdr.aux` stores set its value (§2.1). May sink with its stores. |
| 92 | `TPROBE` | ref | ref | L M | i64 | Linear probe of a guarded JS Map/Set table, matching by identity, exact hash and bits, or hash alone. Returns the entry index or −1; bucket mode returns a live bucket or the one's complement of the terminating empty bucket (§3.6). |
| 93 | `PROF` | lit | — | S | nil | with `POLL_CPU_PROFILE` pending (`--cpu-prof`), samples the frames of site op1 (`IrBuf::sample_sites`: the inlined frames, then the loop frame's word) and goes on in the trace. Recorded only while the sampler runs, at a frame change (`cpu_profile::frame_change`: an inlined `ENTER` charges its caller; a return, `YIELD` and `ITER_NEXT_GEN` the running frame). The backends test the bit and call `trace::sample`, saving the call-clobbered registers live there; a loop with one keeps its invariants out of them, as for `OBAR`/`ABAR`. |
| 94 | `CLZ` | ref | lit | N | i64 | count leading zero bits in the low op2 bits of an `i64` (op2 = 32 or 64); all zero yields op2 |
| 95 | `CTZ` | ref | lit | N | i64 | count trailing zero bits over the same width, including the same result for zero |
| 96 | `NEWCELL` | ref | — | A M | obj | Empty closure cell of the builtin class op1 (`KOBJ`); `FSTORE cell.contents` initializes a captured parameter. |
| 98 | `F32PACK` | ref | — | N | u32 | Round a `flt` to binary32 and return its IEEE bits; a NaN gives the canonical binary32 NaN `0x7fc0_0000 \| sign` (§2). |
| 99 | `F32UNPACK` | ref | — | N | flt | Widen `u32` binary32 bits; a NaN keeps its sign and payload (quieted, §2). |
| 100–103 | `CMPEQ`, `CMPNE`, `CMPLT`, `CMPLE` | ref | ref | N | bool | Compare like-typed `int`, `i64` or `flt` operands without specializing the result; unordered floats satisfy only inequality. |
| 104 | `SELECT` | ref | ref | N | any but nil | op1 an unboxed `bool`, op2 `CARG a b` of two values of the result's type (the `CARG` emits no code): `a` when op1 holds, else `b`; both are computed before it. Folds to the value for a pair of one value or a compare of constants; for signed integer types (`int`, `i64`; never `flt`), a select of the operands of a `CMPLT`/`CMPLE` folds to `MIN` (`(x, y)`) or `MAX` (`(y, x)`); a `bool` select of two sign tests of one `flt` (`c ? x <= 0 : 0 <= x`, either order, or `<` for both) folds to one sign test of `SELECT c (CARG -x x)`. Backends select without a branch (arm64 `csel`/`fcsel`; x86-64 `cmov`, a short branch around a move for `flt`) and fuse a compare only selects use into the select's flags (arm64 fuses every non-PHI `CMPxx` of the select's section; a fused or materialized compare of the pair an earlier compare set the flags for, with nothing between that writes them, reads those flags). |
| 105 | `BSWAP` | ref | — | N | `u16`, `i32`, `u32`, `i64`, `flt` | Reverse the bytes of a raw word, including NaN payload bits for `flt`. |
| 106 | `FTOI32` | ref | — | N | `u32` | JavaScript `ToUint32` of a `flt`: truncate towards zero, then reduce modulo 2³²; NaN and infinities give zero. |
| 107 | `ATLOAD` | ref | — | S | `u8`, `u16`, `u32`, `i32` | Sequentially consistent load of the raw element at address op1. |
| 108 | `ATSTORE` | ref | ref | S | nil | Sequentially consistent store of the raw integer op2 at address op1. |
| 109–114 | `ATADD`, `ATSUB`, `ATAND`, `ATOR`, `ATXOR`, `ATXCHG` | ref | ref | S | `u8`, `u16`, `u32`, `i32` | Sequentially consistent read-modify-write of the element at op1 with op2 (the same raw width); returns the old element. |
| 115 | `ATCAS` | ref | ref | S | `u8`, `u16`, `u32`, `i32` | Sequentially consistent compare-and-exchange at op1; op2 is `CARG expected replacement` of the result's type; returns the old element. |
| 116 | `XASTORE` | ref | ref | S | nil | Relaxed store of an `i64` to a naturally aligned atomic word. Even an overwritten write is observable by other threads. |
| 117 | `NEWTYPED` | ref | lit | A M | obj | Allocates a zeroed GC-inline typed view of the rooted builtin constructor. The literal contains its element kind and small fixed count. |
| 120 | `LPRESENT` | ref | ref | L M | nil | Guard a writable own data element of an exact list op1 at an already bounded `i64` index op2. Reads the auxiliary word; if sparse, reads the capacity, backing pointer and presence bit. A dense plain array falls through without inspecting the bitmap; a locked array or a hole exits before the store. |

Ordering facts the code relies on: `op ^ 1` negates an int compare (LT↔GE, LE↔GT, ULT↔UGE,
ULE↔UGT, EQ↔NE); `op ^ 5` negates a flt compare (LT↔UGE, GE↔ULT, LE↔UGT, GT↔ULE); loads
`FLOAD ALOAD ILOAD XLOAD` and stores `FSTORE ASTORE ISTORE XSTORE` are in the same order,
`store = load + 4`.

### 3.2 `CONV` modes

`op2 = src | dst << 5` with IR type numbers. Allowed pairs: `int→flt` (exact), `bool→int`,
`flt→int` (GUARD mandatory: fails unless the value is integral and in the int range; the
recorder truncates first with `FPMATH trunc` when Python truncates; a rounded result already
outside the immediate range at record time takes the boxed helper path), `int→i64` (payload,
`x >> 17`), `i64→int` (guard fails outside the int range; unguarded when proven in range),
`i64→flt`, `u8/u16/u32→i64` (zero-extend), `i32→i64` (sign-extend), `i64→i32/u32/u16/u8`
(truncate), `val→i64` (reinterpret the boxed bits unchanged; not a numeric conversion),
`flt→f32` (round to the nearest binary32) and `f32→flt` (exact).

**Single precision.** An `f32` value feeds only `ADD`/`SUB`/`MUL`/`DIV` and `FPMATH sqrt` of
`f32`s and `CONV f32→flt`; snapshots, `PHI`s and stores never see one (the verifier checks
the uses). FOLD makes `FPMATH (op a b) f32`, for `op` one of `ADD SUB MUL DIV` or `FPMATH
sqrt`, into `CONV f32→flt (op.f32 a' b')` when `a` and `b` are binary32 values with a free
`f32` form: the `f32` a `CONV f32→flt` widened, a raw `u32` element widened by `F32UNPACK`
read again as an `f32` `XLOAD` (only when nothing that may write memory follows the original
load), or a `KFLT` exact in binary32 (`CONV flt→f32` of it, loop-invariant). Rounding the
double result of these operations on binary32 operands is the binary32 operation (53 ≥ 2·24 +
2 bits), overflow, subnormals and signed zeros included; the operand order is kept (which of
two NaN operands propagates: §2). `FPMATH f32` of a value
widened from binary32 (`F32UNPACK`, `CONV f32→flt`) is that value.

### 3.3 Semantics the reference interpreter fixes

- int ops are on shifted values with Python semantics on payloads; a failing guard exits
  before any effect. `FLOORDIV`/`MOD` follow Python (floor, result sign of the divisor).
  On AArch64, signed integer `MIN`/`MAX` use `smin`/`smax` when FEAT_CSSC is present and
  `cmp; csel` otherwise. Float `MIN`/`MAX` still select the first operand on ties or NaN.
- flt ops: Rust `f64` arithmetic (IEEE, round-to-nearest), result canonicalised by
  `Value::from_f64` (one of the NaNs §2 allows; machine code may keep a payload). `MIN/MAX` select an operand (`fcmp` + `fcsel`, not `fmin`/`minsd`).
- Compares on `val`/heap types are bit compares (Python `is`).
- `ABC`, `UNBOX`, guarded loads, `ERRCHK`, `POLL` and every M-flag op exit on failure.

### 3.4 Load flags

- `SLOAD` op2: `TYPECHECK 0x01` (with GUARD: tag check + unbox to the instruction's type),
  `READONLY 0x02` (never written by the trace: snapshots mark it `NORESTORE`), `PARENT 0x04`
  (side trace: value inherited from the parent exit), `INHERIT 0x08` (with `PARENT`, a
  scratch slot used to reconstruct a sunk object, §5.11), `INTS 0x10` (accept bool
  as int), `GC_LOCAL 0x20` (collector-clearable JS fixed slot; never folded past an
  allocation), `I32 0x40` (inherited `INT` value proved to fit signed 32-bit `i32`, giving
  `Width::I32` / `[i32::MIN, i32::MAX]` in `opt::narrow`).
- `XLOAD` op2: bits 0–1 width (`0` u8, `1` u16, `2` u32, `3` u64), `VOLATILE 0x04` (never CSE or
  forward), `READONLY 0x08`, `VALUE 0x10` (the 64-bit word is a `Value`: typed+guarded like
  SLOAD). Without `VALUE`, width 3 and type `flt` load IEEE binary64, not a tagged word;
  neither the access nor its result needs a type guard. Like a typed native `F64` return,
  an ordered result stays in its FP register, while a NaN's sign is retained and its payload
  cleared. An x86 memory operand may not fuse this conversion away.
  `ATOMIC 0x20` requires `VOLATILE`, width 3 and type `i64`; it reads a naturally aligned
  atomic word with relaxed ordering. `XLOAD` and `XASTORE` atomic addresses are disjoint
  from ordinary IR memory.
  `GUEST 0x40` marks a runtime switch that no IR store writes and only guest code flips (the
  heap's allocation-observer flag, set by `tracemalloc.start`): the load is forwarded from an
  earlier identical one across stores, allocations and helpers, up to the latest `CALLG` or
  helper with `Effects::PYTHON` (a poll leaves the trace; a collection only queues
  finalizers), so one elision guard covers the sites after it up to the next such call.

### 3.5 Bytecode → IR (canonical opcodes, `crates/abi/src/opcodes.rs`)

"P13" = recorded by the numeric-loop recorder, "P14" = recorded with object and call
support, "G" = `CALLG` (inside inlined
frames as §5.5 says), "abort" = the recording stops. A quickened form in place selects
the lowering; the canonical opcode with no matching form uses its generic row.

| Family | Opcodes | IR |
|---|---|---|
| prefix | `WIDE` | recorded as its core instruction (P13); loops whose header is wide are not compiled |
| moves/constants | `NOP MOVE CLEAR LOAD_CONST LOAD_SMALLINT LOAD_NONE LOAD_BOOL LOAD_COMMON_CONST COPY_RANGE` | slot renames and constants, no code (P13) |
| checked locals | `LOAD_LOCAL DELETE_LOCAL` | `NE slot, KVAL(UNBOUND)` guard; delete = rename to `KVAL(UNBOUND)` (P13) |
| cells | `LOAD_CELL STORE_CELL DELETE_CELL CELL_REF MAKE_CELL` | `FLOAD/FSTORE cell.contents` (+`OBAR`, `NE UNBOUND`); `NEWCELL` under an allocation-observer guard. Lazy raw slots stay unboxed until captured; guards distinguish an actual cell from an ordinary object. A delete or unsupported lazy transition uses G. |
| `const` cells | `LOAD_CELL` of a cell whose `CellDesc.constant` is set, under a constant cell ref, initialized at recording | the contents as a constant, no load or guard, under a dependency on the cell (jit.md §16): no bytecode stores into an initialized JavaScript `const` again. Otherwise as cells. |
| functions | `MAKE_FUNCTION` | `NEWFUNC` for up to two inputs; a larger capture-only window builds the live closure tuple and passes it to `capture_function`. Other windows use G. With an environment spec (codegen.md §1.2): the environment tuple is the ref in its frame slot, either one the trace made (`NEWTUPLE` of `undefined` and this site's entries, when the slot is known or guarded `UNBOUND`; at most 64 entries, else G) or the slot's value unboxed as a tuple, into which the site's entries are stored (`ASTORE` + `OBAR`); the function is a `NEWFUNC` whose spec word is `vm::code::CLOSURE_SPEC` and whose first window word is that tuple, its closure as it is, for any number of captures. A callee the trace made this way reads a capture as the ref the trace stored in that entry, else by a load from the tuple. |
| globals/names | `LOAD_GLOBAL` / `LOAD_GLOBAL_CACHED` | P14: `FLOAD dict.keys_version` == K32 guards (globals, builtins) or a dependency on the dict (jit.md §16), then the entry's value through the dict that holds it: `ALOAD (AREF base K)` with `base` `FLOAD dict.entries` (embedded table), `FLOAD dict.table` (detached table: `K` counts words from the table pointer), `FREF dict.inline_values` or `FLOAD dict.external_values` (compact). A holder whose value is in none of these (a projected dict's string values) and a site that is not cached call `global_lookup` and guard `NE UNBOUND`; P13: G |
| | `STORE_GLOBAL DELETE_GLOBAL LOAD_NAME STORE_NAME DELETE_NAME LOAD_LOCALS LOAD_FROM_DICT_OR_GLOBALS LOAD_FROM_DICT_OR_DEREF` | G (code without `OPTIMIZED` is not compiled in numeric-loop traces) |
| attributes | `LOAD_ATTR` forms `_DICT _SLOT _NAMESPACE _CLASS _MODULE _POLY _PROPERTY _GETSET`, `STORE_ATTR` forms `_DICT _SLOT _NAMESPACE _PROPERTY`, `LOAD_METHOD` forms `_FUNC _POLY _MODULE` | P14: `FLOAD hdr.type`, `FLOAD type.version` == K32, `ILOAD/FLOAD` + `NE UNBOUND`, or `KOBJ cached`; stores + `OBAR`; properties inline the accessor frame; P13: G |
| | `LOAD_ATTR STORE_ATTR DELETE_ATTR LOAD_METHOD LOAD_SUPER_ATTR LOAD_SUPER_METHOD` (canonical) | G |
| items | `GET_ITEM_LIST_INT GET_ITEM_TUPLE_INT` | P13: kind guards (`UNBOX list/tuple`, `UNBOX int`), `CONV int→i64`, negative index fix-up (`ADD len` under a sign guard), `FLOAD list.len`/`tuple.len`, `ABC`, `FLOAD list.items` / `FREF tuple.item0`, `AREF`, `ALOAD` (val, or typed+guarded when the consumer needs a type) |
| | `JS_GET_ELEM`, in-bounds `Array.prototype.at` | For a dense exact array, guard `hdr.aux & JS_HOLES == 0` and bounds before loading the own data element. An indexed accessor introduces a hole; unrelated named properties, prototype overrides and write restrictions do not affect an own data read. |
| | `SET_ITEM_LIST_INT` | as above + `ASTORE` + `ABAR list index` when the value may be a heap reference |
| | `GET_ITEM`, `SET_ITEM` (including constant keys), exact native word `array` | `buffer_at` checks the live format, borrow and signed index behind receiver-class and slot-definition guards, through the class's direct provider passed as a constant. A varying immediate index uses the live `buffer_len`, bounds and a scaled offset from element zero; resizing invalidates both layout queries. CSE reuses them across stores and allocations (hoisting them out of loops whose only collecting instructions are allocations), never across a call that can run code; each access `USE`s the receiver, which roots the storage. `XLOAD` / `XSTORE` access the actual bytes, including exported aliases: four bytes for `f` (round before forwarding) and `i` (guard int32 range), eight for `q` and eight-byte `l` (signed i64). |
| | `GET_ITEM_DICT SET_ITEM_DICT` | P14: helper calls (`CALLL`/`CALLS`/`CALLA` + `ERRCHK`); P13: G |
| | `GET_ITEM_STR_INT` | Exact width-1 str (inline or out of line alike): normalize the index, guard bounds and the one-byte width, `XLOAD u8` from the units selected as for `ITER_NEXT_STR`, then load the shared Latin-1 str by code unit; otherwise `str_item` with a `MISSING` exit |
| | `GET_ITEM_K SET_ITEM_K` on a shaped dict | For a present exact string, guard `dict.shape & 0x7fff` against its nonzero string layout and address the fixed word in `dict.inline_values` on the current receiver. JS named reads and writes use the same guard, including when only symbols have data descriptors. Plain stores retain the indexed barrier. Other layouts can use `DPROBE` or the runtime protocol. |
| | `GET_ITEM SET_ITEM DEL_ITEM` (canonical) | Exact sequence and mapping paths when supported; otherwise G. |
| unary | `POS NEG INVERT NOT BOOL` | int/flt: `NEG` (int `M`), `BNOT`; `NOT`/`BOOL` of known kinds fold to the branch-specialised constant after a truth guard; else G (P13) |
| compares | `CMP_EQ CMP_NE CMP_LT CMP_LE CMP_GT CMP_GE`, or `CMP_K` with the same comparison in either operand order | int/flt (mixed via `CONV int→flt`): guard in the observed outcome, result `KPRI true/false` (P13); `None` equality as below; otherwise G |
| | `CMP_IS CMP_IS_NOT` | `EQ/NE` on boxed bits (P13) |
| | `CMP_IN CMP_NOT_IN` | G |
| branches | `BR_TRUE BR_FALSE` | truth of int/flt/bool/None/exact container or `str` (`FLOAD *.len`, `str.length`; a constant for a known `str`) as a guard in the observed direction (P13); an object whose type has neither `__bool__` nor `__len__` is constant true behind its `type.version` guard; a type with either slot, and the `Special` singletons, G. A diamond in the rooted frame whose arms each set one slot from a constant or another slot the trace holds (`x = a if test else b`, or one-armed `if test: x = a`: `LOAD_CONST`/`LOAD_SMALLINT`/`MOVE` of one IR type, no wide int, then the join) and whose outcome guard compares two `int`s or `i64`s becomes, once the observed path reaches the join, a `SELECT` of the two values on that compare (`record::control::Diamond`); the same holds after `BR_CMP_*` |
| | `BR_CMP_VV BR_CMP_VK` | compare guard in the observed direction (P13 for int/flt/identity; else G). Exact strs `==`/`!=` (also value comparisons and JS equality): two Latin-1 char-table loads compare their indices directly, as does a table load against a constant Latin-1 character. Against such a constant `c` and another typed `str`, guard `(str.length ^ 1) \| (str.state & 6) \| (str.data ^ c)` against zero (equal); two typed strs recorded as inline Latin-1, the first of at most 16 units (both guarded inline and narrow, the first's length guarded), compare their lengths and first two data words masked to the first's units; otherwise guard `str_eq` against `True` |
| | `JMP` | forward: nothing; back to the header: `LOOP` + `POLL` (P13) |
| iteration | `GET_ITER` | range/list/tuple in the pre-roll: G (P13; the iterator object then lives in a slot) |
| | `ITER_NEXT_RANGE` | P13: `FLOAD rangeit.{current,step,remaining}` (typed int, guarded), guard `remaining > 0` (exit = exhaustion), `FSTORE` current+step, remaining−1; item = current |
| | `ITER_NEXT_LIST ITER_NEXT_TUPLE` | P13: `FLOAD seqit.sequence` (UNBOX list/tuple), `FLOAD seqit.index`, length guard, `ALOAD`, `FSTORE seqit.index` +1 |
| | `ITER_NEXT_STR` (one-byte str) | `FLOAD seqit.sequence` (typed `str`, guarded: a released iterator exits), `FLOAD seqit.index`, `ABC str.length`, `str.state & 6` zero (one-byte units; wide strs exit); unit = `XLOAD u8 [units + index]`, where units is selected by `str.state & Str::PREFIX_FLAG` for either storage kind: `FREF str.data` inline, or the pointer `XLOAD [FREF str.data + Str::PREFIX_UNITS_OFFSET]` out of line (an append-buffer prefix or a shared slice; an inline str's `SELECT`ed address is a static word instead, so the load never reads past it), loop-invariant for a loop-invariant str, item = guarded `str` `ALOAD` of the runtime's shared one-character str table (`KPTR rt.consts.latin1_chars`, filled at start-up, never changed) at the unit; `FSTORE seqit.index` +1 after every guard. Recorded exhausted or over a wider str: the `str_next` helper |
| | `ITER_NEXT_NATIVE ITER_NEXT_STR` | exact `enumerate`/`zip` over list/tuple/small-range iterators, or exact str iterators over a one-byte str with an item left (stepped as `ITER_NEXT_STR`): inlined, every guard (each source's exhaustion, the count's int guard and `ADDOV`) before every store (each leaf's index, the count), snapshot pc = the `ITER_NEXT`; the row as `NEWTUPLE` + `ASTORE`s when the jump target is a matching `UNPACK`, else `iter_next_leaf`; fused (below): no tuple; other natives: G |
| | `ITER_NEXT ITER_NEXT_NATIVE` (JS `Map`/`Set` iterator, or the native binding stepping one) | iterator class guarded (none for its own `NEWOBJ`), binding class and `BINDING_NATIVE` kind guarded; `ILOAD` table (`None` = done: guarded, the loop exits); guard the iterator's epoch field = the table's epoch word; position vs. the table's entry count: past it, `ISTORE` table `None` (and binding kind `DONE`) and exit the loop; else `ABC`, the entry's key `XLOAD` guarded not `UNBOUND` (a hole exits; the interpreter re-finds the position), value and sequence words, then `ISTORE` position+1, sequence+1, steps+1; an `entries` item is a `NEWLIST` row emitted before those stores. `LoopIter` of an exact `Map`/`Set` (class version, no expando, iterator prototype's `next` guarded) and `keys()`/`values()`/`entries()` make the iterator as `NEWOBJ` + `ISTORE`s (`table_iter::make`), the binding likewise, so a loop that only steps them sinks them |
| | `ITER_NEXT_GEN GET_AITER AITER_NEXT YIELD GET_AWAITABLE SEND RESUME` | abort |
| arithmetic | `ADD/SUB/MUL/TRUEDIV/FLOORDIV/MOD/POW/LSHIFT/RSHIFT/AND/XOR/OR` × `VV VK KV` and in-place `I…VV I…VK` | int×int: `ADDOV SUBOV MULOV FLOORDIV MOD PSHL PSAR BAND BXOR BOR`; flt or mixed: `CONV int→flt` + `ADD SUB MUL`, `/` → `NE b, 0.0` + `DIV` (int `/` converts both), flt `// %` and `**` → `CALLN` helpers (P13); int `**` small exponents P14; other kinds G |
| | `MATMUL…` | G |
| returns | `RETURN RETURN_NONE` | inlined frame: result rename, frame pop (P14); loop frame: abort |
| exceptions | `RAISE RERAISE EXC_ENTER EXC_LEAVE EXC_MATCH EXC_GROUP_SPLIT EXC_GROUP_MERGE WITH_ENTER WITH_EXIT ASYNC_WITH_ENTER ASYNC_WITH_EXIT ASSERT_FAIL` | G (a raise unwinds in the interpreter and the following `th.pc` guard exits) |
| containers | `BUILD_LIST BUILD_TUPLE` | P14 `NEWLIST/NEWTUPLE` + stores (sinkable); P13 G |
| | `LIST_APPEND` | exact list: inline when there is capacity, `list_append` for growth (see §3.6) |
| | `SET_ADD` | exact set: guarded first-slot insertion of an immediate int or `set_add` when no Python is needed (see §3.6); else G |
| | `BUILD_SET BUILD_DICT BUILD_STR BUILD_SLICE DICT_SET LIST_EXTEND SET_UPDATE DICT_UPDATE DICT_MERGE FORMAT_VALUE BUILD_TEMPLATE BUILD_INTERPOLATION` | G (P14: `DICT_SET` `dict_set` when the key needs no Python, `NE MISSING`) |
| unpacking | `UNPACK UNPACK_EX` | exact tuple/list of the observed length: length guard + `ALOAD`s (P13 for `UNPACK`); of a trace `NEWTUPLE`: length and items forwarded by `opt::mem`, the tuple sinks (§5.6); else G |
| | `UNPACK_EX` | exact tuple of the observed length (middle ≤ 12 items): its items (forwarded from a trace `NEWTUPLE`), the middle a sinkable `NEWLIST`; exact list of at least C + X items: `GE` length guard, leading `ALOAD`s, trailing ones from `len − k`, the middle through `slice_get`; else G |
| | JS `CALL` of the `JsControl` intrinsic | array ops over an exact list with a zero header word and the builtin `Array.prototype[@@iterator]` (`Array.prototype` keys guarded or depended on): `BindStart` of a long enough list is the list (the `JS_BR_CMP` identity folds), otherwise and `LoopIter` a `NEWOBJ` array value iterator (sinkable); `BindNext`/`BindSkip` and `ITER_NEXT` of one: `IREF` field loads, `ABC`, `ALOAD`, index store; `BindRest` `slice_get`; `BindClose` nothing (an iterator behind the class's and `Object.prototype`'s keys: no `return`); `ArraySpread` of a list `list_extend`; `Enum` of a plain dict/list/str the `js_for_in` helper; `ArrayIntact` (an array literal destructured from its element registers) `true` behind the same keys; else G (`record/js/control.rs`) |

For `String.match` on a fresh non-global/non-sticky RegExp, the recorder can pass
its immutable compiled program directly to `js_literal_match`. The class and
`Object.prototype` are guarded, the subject is an exact string, and no operation
between literal initialization and the call can have exposed or changed the
wrapper. Its trailing fields use the normal sunk-instance replay on exit. No
match value is guessed: a miss returns null and a hit still produces the full
match array with captures, groups, and (when requested) indices.
For a fresh global, non-sticky literal whose whole expression is one greedy
positive class run, a constant empty replacement on a short Latin-1 string
uses `js_literal_delete`. It copies surviving units in order without spans or
lastIndex traffic (both the initial and final index are zero). A wide or long
string exits before allocation or observable work. Any other constant Latin-1
replacement without `$` of a fresh global, non-sticky literal uses
`js_literal_replace`: the changed spans of a Latin-1 subject, written once at the
result's exact length, again without lastIndex traffic; a wide subject exits before
any effect. All three lowerings require the
literal's exact four initialization stores and exclude intervening effects.

For a default-limit `split` on a traced RegExp literal, a pure Latin-1 prefilter
miss returns a fresh singleton list containing the original string.
Possible separators (including zero-width ones) or changed matcher
protocols resume at the ordinary call.

A string `LoopIter` guards `String.prototype`'s iterator slot and the public `next`
selected at acquisition. Native steps over inline Latin-1 use a bounds-checked byte load
and the shared character table, updating the binding index only after all guards pass.
Wider inputs retain code-point and surrogate-pair handling; close still looks up `return`.

**Equality with `None`.** `CMP_EQ`/`CMP_NE` and their fused branches use identity when the
other operand's tag fixes an exact builtin, or its versioned type inherits `object.__eq__`
(and `object.__ne__` for `!=`). A guard miss resumes at the comparison, so an override can
return any object, raise, or run reflected comparison. Unversioned classes use rich dispatch.

**Dense JS push.** A traced single-element push with room checks its backing capacity
against the JS maximum length before storing. Together with `length < capacity`, this
proves the returned length is an immediate; no post-store overflow exit can replay the
push. Small dense JS backing buffers grow within arena size classes while the requested
length still fits. Python list capacity and buffers with JS metadata keep their own policy.

**Modular sums.** If FOLD has not lowered the constant `MOD` (§10) and its immediate-int
dividend sums a residue of the same positive modulus with another term, the backends try a
conditional subtraction. An unsigned range check accepts the candidate only in
`[0, modulus)`; all other sums take signed remainder. Loop-entry values need not be reduced.

**Unit slices.** Exact lists and tuples with `None` or immediate-int bounds and a step of
`None` or `1` can copy up to twelve items with `NEWLIST`/`NEWTUPLE` and item loads and
stores. Clamp the bounds against the current length and guard the recorded count before
allocating; keep the source owner live across the allocation even if its storage pointer
forwards from an earlier load. Exact tuples preserve full-slice identity and reuse the
empty tuple for an empty slice. A dynamic slice-object key guards its exact type and step
before loading its immutable start and stop. Other shapes use the existing helpers or
interpreter.

When both slice copies die in `l[a:b] = l[a:b][::-1]`, the recorder rolls them back if the
list ref and both bounds agree (including equal constants in `GET_ITEM_K`/`SET_ITEM_K`).
The exact-list, sorting-state and bounds guards all resume at the first slice. Lists of up
to 32 items use `LREV` and `OBAR`; larger lists use the range helper and its indexed
remembered-card barrier. Nothing calls Python or collects during the swaps. `LREV` invalidates
forwarding of list item or unknown-memory accesses, not the list's length or storage pointer.

**Fused loops.** A loop whose header is an `UNPACK` fused by its `ITER_NEXT`/`ITER_NEXT_NATIVE`
(the interpreter writes the row into the `UNPACK` targets and continues at header+1) is
anchored at header+1: the `JLOOP`, the hot counter and the recorder's start pc
(`jit_api::patch_anchor`, jit.md §7). The recorder lowers the fused `ITER_NEXT` with all its
guards first (snapshot pc = the `ITER_NEXT`, which the interpreter re-executes to leave the
loop), then writes the targets directly with no tuple (`record::iter::fused_row`). Its resume pc
is target+1 = the start pc, so the loop closes as an ordinary one does.
| calls | `CALL CALL_KW CALL_METHOD CALL_EX` forms `CALL_PY_EXACT CALL_METHOD_PY_EXACT CALL_KW_PY_EXACT` | P14 inlined frames (callee identity + `func.version` guards, frame marker in snapshots); P13: G |
| | `CALL_NATIVE CALL_METHOD_NATIVE CALL_BUILTIN_TYPE` | P14 whitelist (`len`, `abs`, `min`, `max`, `math.*`, `float`, `int`, `isinstance`) → IR or helpers; P13: G |
| frame entry | `ENTER` | inlined frames: UNBOUND constants for non-parameter locals (P14); function traces P14 |
| imports, classes, patterns | `IMPORT_NAME IMPORT_FROM IMPORT_STAR LOAD_BUILD_CLASS MATCH_SEQUENCE MATCH_MAPPING MATCH_KEYS MATCH_CLASS GET_LEN` | G |
| entry bytes | `JLOOP JENTER` (0xe0, 0xe1) | a root trace reaching a compiled header aborts (`inner loop`); side traces link (P14) |

### 3.6 Inline fast paths

Interpreter fast paths written as IR instead of helper calls. Their alias classes and lifetimes
are `opt::mem`'s (§11).

**Dict identity probe.** A recorded identity hit for an immediate `int` or exact `str` can
specialise to the dict's mode and index width, regardless of its position in the probe sequence.
The recorder guards the mode and both bounds of the current slot count for that index width:
`(0, 256]`, `(256, 65536]`, or `(65536, 2**32]`. This also rules out a cleared dict without
a buffer. It guards `hash != -1`: an int key of `-1` requires remapping and a string key
with hash `-1` has not been hashed yet.

`DPROBE` starts at `hash & (slots - 1)`. It skips `DUMMY` indexes and checks the stored
key's identity before loading the candidate's hash (from the entry in general mode,
from the key in string-only mode). In entry and bucket modes an identity hit succeeds
and `EMPTY` exits. In absence mode `EMPTY` succeeds (returning the width's unsigned
sentinel) and an identity hit exits. A hash match without identity always exits before
the bytecode so the interpreter can check equality. Otherwise the probe
advances `perturb >>= 5; bucket = (bucket * 5 + perturb + 1) & (slots - 1)`, with
unsigned `perturb` starting at the hash. Identical probes may CSE only across code that
cannot change the table.

Bit 15 of `dict.shape` denotes a string-only projection over a detached mixed table:
neither arity nor the template pointer is valid under the masked guard. Guards that
read `dict.literal_owner` must prove `0 < dict.shape < 0x8000`; whole-shape equality
tests compare the unmasked word.

For a computed string key on a compact dictionary with a complete shape, `DPROBE` searches
the recorded, rooted template's immutable keys. A matching receiver shape guarantees the
same spellings in the same positions, even for a different template. The index addresses
`dict.inline_values` on the **current receiver** for both loads and overwrites. The template
never supplies the property value. Missing or equal-but-nonidentical keys exit before access.

On a certified materialized JS dictionary, a computed string read, overwrite or `in`
test can instead follow the live detached table using the key's cached hash. The
certificate does not pin positions, sizes or buffers. A hit proves an own data
property; a miss does not establish absence from the prototype chain.

`TPROBE` on JS collection storage uses the table's linear probe and current mask. Its
layout word selects how an entry matches (`TableProbeMatch`): **identity** (bit equality),
**exact** (equal hashes and bits; equal hashes with other bits exit) or **hash** (the first
entry with the query's hash; never exits, and the key operand is not read).
The recorder guards a normalized immediate integer or identity-only heap tag before using
bits alone for equality. A `flt` key observed as an int converts with the guarded
`CONV flt→int` (`-0` is `0`, as SameValueZero has it); one observed as a nonintegral float
is guarded non-NaN and unequal to its truncation and compares by its boxed bits. Exact
strings require a cached hash; a same-hash nonidentical string exits for content
comparison. Boxed JavaScript primitives retain object identity; `BigInt` and `Symbol`
wrapper objects never qualify for fast paths that guard the corresponding primitive type.
A word-sized `BigInt` key is unboxed and hashed in IR as the table hashes it,
probes in hash mode with a constant key operand (so a query nothing stores stays sunk), and
on a hit guards that the found key is a word-sized `BigInt` of the same value (the entry
position of a bucket-mode hit is read from the slot array). An existing `Set.add` needs no
store. On a proved insertion or deletion, the trace passes the bucket to the table's
mutation routines without hashing or walking the probe chain again. They retain
responsibility for growth, compaction, iterator positions, GC barriers and hint
invalidation. Deletion shifts the rest of the probe run back, so every occupied slot names
a live entry and only an empty slot ends a miss. A layout change or ambiguous comparison
exits before mutation.

For an observed own miss on a computed string key, the recorder can instead guard a
clear bit in the **live** template's 16-bit key filter. Each own key sets `hash & 15`'s bit
when the template is sealed. The receiver must still have a nonzero shape and the query
must have a cached hash. A clear bit skips only this object's table probe; the prototype
link and subsequent reads keep their usual guards. A set bit proves nothing. When the
filter cannot prove the recorded miss, an absence-mode `DPROBE` can follow the full probe
sequence on the live template or on an embedded table guarded for its layout. The trace
does not pin a particular receiver shape. Unsupported layouts and comparisons keep the
runtime lookup.

- **Get** (`d[k]` or `d.get(k, ...)`) loads through the returned physical entry index.
- **Store of an existing key** only specialises on unwatched dicts and non-lazy-import
  values. A changed value gets an `ASTORE`, a mutation-count increment and `ABAR` for
  a heap edge. The barrier uses the entry index, not the hash bucket or a word offset.
- **Delete** asks `DPROBE` for the bucket instead of the entry index. It replaces the
  entry with `HOLE`, replaces the bucket with `DUMMY`, decrements `dict.used`, resets
  `dict.keys_version`, and increments `dict.mutations`. Append credits are unchanged.
  C API-watched or JIT dependency-marked dicts stay on the helper path so their
  notifications run as in `remove_at`.
- **Insertion and resize** still go through the helper. Interior pointers into index
  and entry buffers are never stored in snapshots.

**Set probe.** An exact `set` or `frozenset` type guard proves the `[hash, key]`
bucket layout and that `set.cap` is zero or a power of two. `in`/`not in` can
guard an unallocated table, an empty bucket (`UNBOUND`), or a bucket holding
the key by identity. The first index is `hash & (cap - 1)`; the capacity is
checked before dereferencing `set.entries`. The key is a guarded immediate
int (hash is its payload, with `-1` remapped to `-2`), or exact str (guard
the cached `str.hash` against `-1`). Up to four buckets can be recorded:
before advancing past a bucket, guard the observed hash mismatch or dummy
and whether the next step is linear or perturbs the index. Longer chains
and nonidentical keys with a matching hash use the existing lookup. Bucket
loads are mutable: aliasing stores and calls that can mutate the set
invalidate them. Interior pointers never appear in snapshots.

**Set mutation.** `SET_ADD` and `set.add` can insert an immediate int only
into an empty first bucket when `(filled + 1) * 5 < (cap - 1) * 3`.
`set.remove` and `set.discard` can remove an identical first-bucket key
when no compaction is due (`cap > 64` or `(filled - used + 1) * 8 <= cap`).
Method calls also guard the callee identity. All guards precede stores.
Insertion writes hash and key and increments `filled` and `used`; deletion
stores hash zero and the dummy (`MISSING`), and decrements `used` without
changing `filled`. Both increment `mutations` just like the interpreter.
Neither adds a heap edge or replaces the bucket buffer, so no barrier is
required. Helpers handle other cases, including growth, compaction, and
inserting heap keys with the runtime's indexed write barrier.

**List tail operations** (exact lists, with the callee identity guarded for method calls).
`LIST_APPEND` and `list.append(v)` with spare capacity:

```
n = FLOAD l list.len; c = FLOAD l list.cap; ULT n c   (exit: full, the helper grows it)
p = FLOAD l list.items; ASTORE (AREF p n) v; FSTORE (FREF l list.len) (ADD n KI64 1); ABAR l n
```

The item comes first, then the length that makes the collector trace it, the same order as
the inline instance store (§3.5). There is no GC point between them. `opt::mem` forwards a
later `list.len` to `n + 1`. The variable-index `ASTORE` may alias every item of possibly
aliasing lists, so it kills them. A sunk `NEWLIST` never takes an append: `ir::sunk::store_target`
refuses list header stores and items at or past the count, so the list escapes instead.

On the full path, `EQ n c` guards the `list_append` helper: a later execution with spare
capacity can take a side trace with inline stores instead. For a fresh inline list whose
length and capacity are both known, the comparison folds away.

`list.pop()` without an index guards `list.len != 0`, loads the last value, clears that
slot to `None`, and stores the decremented length. Removing the reference does not need a
barrier. The empty-list guard exits before the call so the interpreter raises `IndexError`;
indexed pop and subclass methods do not use this path.

**Allocation fast path:** not an IR form. `NEWTUPLE`/`NEWLIST`/`NEWOBJ`/`NEWCOMPACTDICT`/`NEWFUNC` stay single guarded
instructions (§6.2), and the backend may inline the GC's size-class cursor bump in their
lowering. The recipe is documented on `gc::Heap::cursor_addr`, with all offsets exported by
`gc`:

- **Where:** `c = heap.cursor_addr(SizeClass::for_size(size), kind)`, a constant for the runtime's
  lifetime. Its fields are reloaded on every allocation: any slow-path allocation or
  collection refills or empties it.
- **Bump:** load `slot = top`, compare it unsigned with the cursor's `limit`. If `slot >= limit`, pop from the sparse word and set the relevant side bits, or call the helper if there are no granted slots. Otherwise
  store `slot + class.bytes()` as the new `top` and write
  `heap.header_words(ty, kind, class.layout())` at `slot`. The pointer bump does not write bitmaps. Allocation totals are maintained by the heap,
  not by the inline sequence.
- **Initialise:** set every traced payload word before the next GC point, since slots are not
  zeroed. For a tuple, `len` plus `None` items. For a list of at most `INLINE_MAX` items, the
  struct words `objects::list::fresh_layout` gives (the items pointer is the object's address
  plus the inline area's offset) and `None` inline items. A compact `NEWCOMPACTDICT` holds its
  frozen literal template and a private inline value window. After guarding the shape, native
  code addresses a slot directly from the receiver; the lookup table belongs to the template. For an instance, exactly what
  `alloc_object` does (`objects::instance::fresh_layout`/`FreshLayout::aux`): `hdr.aux` with the
  capacity, limit and bound count, the bound inline slots `None`, every trailing field
  `UNBOUND`. Both backends implement it (`asm::inline_alloc_plan`, `arm64::inline_alloc`,
  `x64::inline_alloc`); the GC side of the contract is docs/contracts/gc.md "Inline allocation
  in compiled code".
- **Constant instance initializers (AArch64):** a guard-free sequence of stores to the new
  instance may copy its final words from read-only trace data instead of storing each constant
  separately. Every initialized word is accounted for; an unrelated access, call or guard ends
  the sequence. The bump and sparse paths write the complete header; the successful refill
  writes only payload and `aux`, preserving the allocator's GC flags. Every execution still
  allocates its own object, and the original IR constants remain trace roots.
- **Closures (`NEWFUNC`, AArch64):** a closure of at most two captures without optional
  inputs or a docstring, made by a constant parent whose globals are an exact dict with a
  cacheable keys version (`asm::inline_func_plan`), is built in place: the function from a
  literal image of what `vm::function::try_new` writes (`vm::function::image`), its closure
  tuple from the tuple cursor, then the next function version, the boxed tuple and
  `globals['__name__']` stored over the image. Checks precede every store: no function
  watcher, the counter neither exhausted nor at its last version, and the globals' keys
  version the `__name__` entry was found under. The tuple is complete before the function's
  grant, so any failure (a check, or a size class without a contiguous or sparse slot)
  calls `new_function` with at most an unreferenced tuple made.
  A parent that is not a constant (a frame function read from its header) qualifies below
  two captures: the recorder leaves the function it ran in the unused window word `w1` as a
  witness, the image is built from the witness's namespaces, and two compares of the
  parent's `globals` and `builtins` against them come first, leaving through the
  instruction's exit on a mismatch.
- **Always the helper** for large sizes, for empty tuples, for lists with a heap buffer, and
  for types with a finalizer (`HAS_FINALIZER`, registered by `finish_object`; the flag only
  appears with a namespace change, which fails the `type.version` guard the recorder emits
  before every `NEWOBJ`).
- **The slow block** stays inline after the fast path. On AArch64 a cursor bump does not
  evict live call-clobbered registers: only the refill block saves them on the native
  stack, which the collector scans, and restores them before either continuation. On
  x86-64 the allocator evicts call-clobbered registers before the allocation.
- **No check needed for** stress and verify modes: the cursor refill enforces both, and stress
  grants one slot per refill. The guard and the GC-point rule are unchanged: the instruction
  is a GC point on every path.

Exposing the cursor in IR would break sinking (which recognises the allocation opcodes), DCE
of unused allocations, and the GC-point rule (the allocation is a GC point on every path).

## 4. Field ids (`ir::Field`, op2 of `FLOAD`/`FREF`)

Offsets in bytes from the object address. Kinds: `val` (a `Value`, typed+guarded loads allowed),
`u64`→i64, `u32`, `u16`, `u8`, `ptr`. `ro` = never written by traces. The objects' fields are
private; offsets are derived from the `#[repr(C)]` definitions cited and re-checked by the
`ir` unit tests against layout constants once the owning crates export them.

| Id | Field | Offset | Kind | Source |
|---|---|---:|---|---|
| 0 | `hdr.type` | 0 | ptr | `GcHeader::TY_OFFSET` (crates/abi/src/header.rs:243-262) |
| 1 | `hdr.gc` | 8 | u8 | `GcHeader::GC_OFFSET` |
| 2 | `hdr.aux` | 12 | u32 | `GcHeader::AUX_OFFSET` (instance: capacity bits 0–7, used 8–15, limit 16–23) |
| 3 | `type.version` | 16 | u32 | `Type.version` (crates/objects/src/typeobj.rs:210-216) |
| 4 | `list.len` | 16 | u64 | `List.len` (crates/objects/src/list.rs:36-44) |
| 5 | `list.cap` | 24 | u64 | `List.cap` |
| 6 | `list.items` | 32 | ptr | `List.items` (inline items, when used, start at offset 48) |
| 7 | `tuple.len` | 16 | u64 ro | `Tuple.len` (crates/objects/src/tuple.rs:27-30) |
| 8 | `tuple.item0` | 24 | val ro | first inline item (`FREF` base for `AREF`) |
| 9 | `dict.used` | 16 | u64 | `Dict.used` (crates/objects/src/dict.rs:49-63) |
| 10 | `dict.keys_version` | 76 | u32 | `Dict.keys_version` |
| 11 | `func.kbase` | 48 | ptr | `Function.kbase`: its code's `KBASE` once linked, the unlinked header's (`vm::code::unlinked_kbase`) before; the entry word and arities are in the K block header before it |
| 12 | `code.entry` | `Code::ENTRY_OFFSET` | ptr | the entry word of a code (base: the `func.code` pointer), null until prepared |
| 13 | `func.code` | 16 | ptr | `Function.code` |
| 14 | `func.version` | 12 | u32 | `Function.version` (the header's `aux` word) |
| 15 | `code.argcount` | `Code::ARGCOUNT_OFFSET` | u32 | the positional parameter count of a code (base: the `func.code` pointer) |
| 16 | `func.globals` | 24 | val | `Function.globals` |
| 17 | `func.builtins` | 32 | val | |
| 18 | `func.defaults` | 72 | val | a full function's tail (after the `__dict__` field at 56); a compact function has no such word, no trace loads it |
| 19 | `func.kwdefaults` | 80 | val | as `func.defaults` |
| 20 | `func.closure` | 40 | val | |
| 21 | `cell.contents` | 16 | val | `ClosureCell.contents` (crates/vm/src/cell.rs:19-22) |
| 22 | `rangeit.current` | 16 | val | `RangeIter.current` (crates/objects/src/range.rs:54-59) |
| 23 | `rangeit.step` | 24 | val | `RangeIter.step` |
| 24 | `rangeit.remaining` | 32 | val | `RangeIter.remaining` |
| 25 | `seqit.sequence` | 16 | val | `SeqIter.sequence` (`None` = exhausted; crates/objects/src/seqiter.rs:27-31) |
| 26 | `seqit.index` | 24 | u64 | `SeqIter.index` |
| 27 | `th.pc` | 0 | ptr | `abi::Thread.pc` (crates/abi/src/thread.rs:79-104) |
| 28 | `th.base` | 8 | ptr | `Thread.base` |
| 29 | `th.poll` | 16 | u32 | `Thread.poll` (volatile: never CSE'd) |
| 30 | `th.depth` | 20 | u32 | `Thread.depth` |
| 31 | `th.exc` | 24 | val | `Thread.exc` |
| 32 | `th.stack_end` | 40 | ptr | `Thread.stack_end` |
| 33 | `th.high_water` | 48 | ptr | `Thread.high_water` |
| 34 | `th.recursion_limit` | 56 | u32 | `Thread.recursion_limit` |
| 35 | `method.func` | 16 | val ro | `BoundMethod.function`, `__func__` (crates/objects/src/descr.rs:97-103) |
| 36 | `method.self` | 24 | val ro | `BoundMethod.receiver`, `__self__` |
| 37 | `gen.state` | 16 | u8 | `GenCore.state` (crates/vm/src/generator.rs:184-207): 0 created, 1 suspended, 2 running, 3 finished |
| 38 | `gen.pc` | 24 | u32 | `GenCore.pc`, the resume pc (word offset) |
| 39 | `gen.yield_pc` | 28 | u32 | `GenCore.yield_pc` |
| 40 | `gen.image_top` | 40 | u32 | `GenCore.image_top` |
| 41 | `gen.func` | 48 | val ro | `GenCore.func` |
| 42 | `gen.image` | 112 | val | first slot of the inline slot image (`size_of::<GenCore>()`); `FREF` base for `AREF`/`ALOAD`/`ASTORE` like `tuple.item0`. A separate alias class in `opt::mem`, keyed by the generator |
| 43 | `gen.frame` | 64 | val | `GenCore.frame`: the cached `gi_frame` object, or `None` |
| 44 | `dict.slots` | 48 | u64 | `Dict.slots` (crates/objects/src/dict.rs:52-69): index table size, power of two or 0 |
| 45 | `dict.indices` | 56 | ptr | `Dict.indices`: entry numbers, `index_width(slots)` bytes each, `max` = EMPTY, `max-1` = DUMMY |
| 46 | `dict.entries` | 64 | ptr | `Dict.entries`: `[key, value]` words, `[hash, key, value]` when `mode & 1`; base of `AREF` (own alias class) |
| 47 | `dict.mode` | 72 | u8 | `Dict.mode`: bit 0 general (hashed entries), bit 1 watched, bit 2 keys-version JIT dependency, bit 3 displaced insertions (initialized probe-dependency flags) |
| 48 | `dict.mutations` | 80 | u64 | `Dict.mutations`: bumped by every change |
| 49 | `str.hash` | 16 | u64 ro | `Str.hash` (crates/objects/src/string.rs:30-35): cached hash, `-1` until computed; `Version` lifetime |
| 50 | `gen.send_slot` | 32 | u32 | `GenCore.send_slot`: the image slot the next resume writes the sent value into, `NO_SEND_SLOT` for none |
| 51 | `gen.flags` | 20 | u32 | `GenCore.flags`: `ASYNC_RUNNING`, `ASYNC_HOOKS_INITED`, `FINALIZER_REGISTERED`, … (guarded by async-generator steps, `record::coro`) |
| 52 | `str.length` | 24 | u64 ro | `Str.length` (`Str::LENGTH_OFFSET`): code points; `Immutable` lifetime |
| 53 | `str.state` | 32 | u32 ro | `Str.state` (`Str::STATE_OFFSET`): bits 0-2 the unit width (1, 2, 4; 0 reads as 1), bit 3 ASCII, bit 4 interned (set later, hence `Version` lifetime; the width bits never change), bit 6 `Str::PREFIX_FLAG` (units out of line: in an append buffer, or shared with another str as a slice; only strs of at least 64 units) |
| 54 | `str.data` | 40 | u8 ro | first payload byte (`Str::DATA_OFFSET`; zero for the empty str); a one-byte read is valid for every str; `FREF` base of indexed unit loads (`ADD` + `XLOAD`) behind a `str.state & PREFIX_FLAG == 0` guard; behind `PREFIX_FLAG` set, the units start at the immutable pointer `XLOAD [FREF str.data + Str::PREFIX_UNITS_OFFSET]` instead; `Immutable` lifetime |
| 59 | `set.used` | 32 | u64 | The number of live keys (`set` and `frozenset`) |
| 60 | `set.entries` | 16 | ptr | The bucket array, each bucket an `i64` hash followed by its boxed key |
| 61 | `set.cap` | 24 | u64 | Bucket count, zero or a power of two |
| 62 | `set.filled` | 40 | u64 | Live keys plus dummies |
| 63 | `set.mutations` | 48 | u64 | Mutation epoch (checked after reentrant equality) |
| 98 | `realm.random_state` | `RtShared` layout | u64 | `FREF` names the first of the realm's two GIL-protected xorshift state words. Both are disjoint from heap objects and buffers but not from arbitrary raw addresses. |
| 108 | `dict.table` | 24 | ptr | A detached dict's table pointer (`Dict::DETACHED_TABLE_OFFSET`; `dict.mode & (INLINE \| DETACHED) == DETACHED`): the buffer that starts with the table's metadata, replaced by a rebuild or a growth and null after a clear. Base of `AREF` (own alias class): the entries start `Dict::DETACHED_ENTRIES_OFFSET` = 72 bytes in, so entry word `w` is item `9 + w`. The same word is `dict.used` on an embedded table and `dict.literal_owner` on a compact dict (§11.1). Loaded only where the dict's keys version is checked (a guard or a dependency), which a clear, a rebuild and a growth all reset |
| 109 | `gen.image_capacity` | 44 | u32 | `GenCore.image_capacity`: the slots the object's inline image holds; read-only on traces (guarded before an inline async body's suspension stores its live slots) |

Instance inline values: `IREF obj, i` → `obj + 16 + 8*i` (`Instance` is a bare header followed by
`capacity` values; crates/objects/src/instance.rs:38-80). The `th.*` fields take `REF_TH` as op1.

## 5. Snapshots (`ir::SnapShot`, `ir::SnapEntry`)

### 5.1 Records

```rust
#[repr(C)] pub struct SnapShot {
    pub mapofs: u32,  // first word of this snapshot in the trace's snapmap
    pub nent: u16,    // words in the map (entries + 2 per frame marker)
    pub ins: IrRef,   // first instruction covered: guards at refs >= ins (until the next snapshot) use it
    pub pc: u32,      // resume pc: word offset in the innermost frame's code (the guarded instruction)
    pub topslot: u16, // highest slot extent (exclusive) over all frames, relative to the loop BASE
    pub depth: u8,    // inlined frames in this snapshot
    pub flags: u8,    // SNAP_SYNC = 0x01
    pub count: u32,   // exits taken (runtime)
    pub mcofs: u32,   // assembler: offset of the code the snapshot covers (0 before assembly)
}
```

`SNAP_SYNC`: the interpreter state is already in memory (after `CALLG`): an exit restores
nothing and resumes at the published `(th.pc, th.base)`. The exit number of a guard is the
number of its snapshot.

### 5.2 Entries (64-bit words, `snapmap`)

```text
bits  0-15  ref    IR ref of the value (constant refs restore without registers)
bits 16-23  flags  NORESTORE 0x01, FRAME 0x02, SINK 0x04, GEN 0x08, STORE 0x10, I32 0x20
bits 24-47  slot   slot index relative to the loop frame's BASE (unsigned)
bits 48-63  aux    FRAME: the callee frame's ret_dst; otherwise 0
```

- Value entries list the live slots (the live set, codegen.md §1.3.2, of the snapshot pc for the
  innermost frame; for each caller the live set at its resume pc minus `ret_dst`), ascending by
  slot within a frame. `NORESTORE`: the slot already holds this value (unmodified `SLOAD` of
  that slot, or `READONLY`). `SINK`: the ref is a sunk allocation (`NEWTUPLE/NEWLIST/NEWOBJ`
  with `r == RID_SINK`): the exit allocates it and replays its sunk stores; entries with the same
  sunk ref share one object. `I32`: the `i64` ref carries a signed 32-bit integer in its low 32
  bits (bits 32–63 are unspecified); exits (`BoxType::I32`, `exit::restore`, fast exit blocks,
  side-trace heads, and the reference interpreter) sign-extend the low 32 bits and box directly
  as an immediate 47-bit `INT` without allocating or triggering `ExitSnapshot::unsinks`.
- **Frame marker** (one per inlined frame, outermost first, placed before that frame's value
  entries) = two words. Word 1: `FRAME`, `slot` = the callee's BASE relative to the loop BASE
  (the caller's call window `B`, F2), `ref` = the callee function (`KOBJ func`), `aux` =
  `ret_dst`. Word 2 (raw): bits 0–31 the caller's resume pc as a word offset in the caller's
  code (the word after the call's X word), bits 32–47 the `FrameInfo` flags, bits 48–63
  `nargs`. Flag bit 15 (`record::FRAME_CONT`, never a real `FrameInfo` flag of an inlined
  frame) marks a `CONT` frame: its return word gets `FrameKind::Cont` and its `FrameInfo` the
  other flag bits (`CONT_INIT` for a class call's `__init__`, §5.7). Restoring writes the callee header exactly as `frame::enter_py` (F2/F4,
  `docs/contracts/vm.md` §3, crates/abi/src/frame.rs): `BASE-4 = CallerBase(caller BASE)`,
  `BASE-3 = FrameRet(caller code + resume, PY)`, `BASE-2 = function`, `BASE-1 =
  FrameInfo(ret_dst, flags, nargs)`; the caller's code is the enclosing marker's function's (the
  trace's start code at depth 0).

### 5.3 Restore (`x2_jit_exit`)

For snapshot `n` of trace `T`: if `SNAP_SYNC`, skip to step 4. (1) For every value entry
without `NORESTORE`: its value is the constant (`IrBuf::const_bits`), or the register/spill of
the ref (`r`, `s` in the trace's final IR; among the `RENAME`s of that ref with `op2 <= n`, the
one with the highest `op2` overrides `r` and `s`, as LuaJIT's `snap_renameref`; the location
is then the spill slot when `s != 0`, else the register `r`: spill wins, as `snap_restoreval`),
boxed by the ref's IR type (§2); `SINK` refs are
materialised once. (2) Frame markers write the four header words. (3) `th.depth += depth`,
`th.high_water = max(high_water, BASE + topslot)`. (4) Publish `th.pc = code(innermost).at(pc)`,
`th.base = innermost BASE`; `count += 1`; return the exit word. `IrBuf::regsp(snapno, ref)`
implements the `r`/`s`/`RENAME` lookup for exit.rs.

### 5.4 Exit kinds

Normal guard: resume at the instruction (re-executed by the interpreter). `ERRCHK`: the helper
raised (every `ERRCHK` starts its own snapshot and is that snapshot's only guard, so the exit
kind is a property of the snapshot; the verifier checks it); restore as normal, then return the raise word so the driver unwinds from `th.pc` with
the pending exception. `POLL` and every other exit: `x2_jit_exit` services pending poll bits
before returning (else the `J*` handler would re-enter at once).

### 5.5 `CALLG`

`CALLG k` (k = `K32` word offset of the instruction) in the loop frame: the backend writes every value
entry of the current snapshot without `NORESTORE` into its slot (as an exit would), publishes
`th.pc`/`th.base`, calls the stepping helper (`CallInfo` "step", §6), then the recorder emits:
`FLOAD th.pc` == `KPTR(next pc)` and `FLOAD th.base` == `BASE` guards on a `SNAP_SYNC` snapshot,
and every later slot read re-`SLOAD`s. Before the `CALLG` of a `CALL`/`CALL_KW`/`CALL_METHOD`,
the recorder pins the callee in `R[B-2]` on the instruction's snapshot (`generic::callg`): a
class by identity, any other heap callee by `FLOAD hdr.type == KPTR(type)`. The callee ran no
Python frame at recording, so a polymorphic site that later reaches a Python callee exits
before the call, where a side trace can inline it.

**Inside inlined frames** (`CALLG k #d`, `d` != 0: the distance in words from the instruction
to the one the recorded step went on at). The frames exist only in the trace, so the step
makes them real as an exit through the snapshot would (§5.3): the backend writes the value
entries of every frame and, per frame marker, the four header words (`asm::Asm::step_frames`),
then calls `exit::x2_jit_step_frames(th, pc, innermost base, next, frames, top)`: `frames` is
the number of frames with a bit per `GEN` frame and one for any `CONT` frame, `top` the
innermost frame's top. It adds
the frames to `th.depth`, raises the high-water mark, links the handled-exception entry of each
inline async body's coroutine (slot 0 of its `GEN` frame) and steps. The recorder first boxes
wide ints in every frame and makes the coroutine of each inline async body that has none
(`JS_CORO_NEW`): the snapshot has no `EAGER_LAZY` marker, no generator marker, no sunk object
and no deferred store, so machine code alone writes it. Outcomes:

- The step ended at `next` in the same frame and made no frame object for an inlined frame:
  the helper unlinks the entries, takes the frames off `th.depth` and returns `STEP_EXIT`; the
  trace goes on. `th.depth` never counts inlined frames while trace code runs.
- Any other boundary in the driver (a caught exception, another branch, an entered frame), or
  a frame object made for one of the frames (it reads its frame on the stack): the frames stay
  real, the helper returns `STEP_ELSEWHERE`, the trace leaves through its step exit and the
  engine continues the driver at the published pair. No guard and no `SNAP_SYNC` snapshot
  follows such a `CALLG`.
- A driver exit word (an exception out of an `ENTRY` frame): as in the loop frame.

After it the recorder forgets the loop frame's slots (they load on demand) and loads at once,
before anything can collect, every slot of the frame the step ran in that is live at `next`.
The inlined frames between keep their refs, as do header words, saved words and an async
body's coroutine: nothing writes a frame the instruction did not run in but through a frame
object, and a step that made one leaves the trace.

The step's snapshot is its own (no guard uses it). In a trace that is no loop, an entry of an
inlined frame is `NORESTORE` in it when that frame's memory still holds the value from the
step before: the same ref (or that slot's load after the step), that step still the trace's
last `CALLG`, and no call point (`IrOp::is_call_point`) since, because a helper may run code
above the loop frame and a collection clears what no frame reports. A frame's function word
is always written.

Not stepped (the callee is then not recorded through): a frame stack with a generator body,
an inlined consumer, an elided raise or an overridden snapshot.

On arm64, `th.pc` and `th.base` are adjacent words. Calls and fast exits publish the pair
with one `stp`; an exit from an inlined frame supplies its innermost base.

### 5.6 Sunk allocations and the unsink protocol

The sink pass (`opt::sink`, LuaJIT `lj_opt_sink.c`) removes allocations (`NEWTUPLE`,
`NEWLIST`, `NEWOBJ`, `NEWITER`; `ir::sunk::is_alloc`) that nothing but snapshots, stores into
themselves and other sunk allocations use. After it, the buffer is in register mode (`sink_tags`); the removed
allocation, each of its stores at a constant location (`FSTORE` through `FREF alloc f`,
`ISTORE` through `IREF alloc i`, `ASTORE` through `AREF` of `FREF alloc tuple.item0` or `FLOAD
alloc list.items` with a `KI64` index; `ir::sunk::store_target`), each `OBAR`/`ABAR` on it and each
`PHI` joining two sunk allocations carry `r = RID_SINK` and emit no code (no kept instruction but
an address computation of its sunk stores uses a sunk allocation); snapshot entries of a sunk
allocation carry `SINK`.

**Nested sinking.** A value stored at a constant location into an allocation, and a `NEWITER`'s
sequence, escapes only if that allocation does (the mark pass propagates owner → value to a
fixpoint together with the `PHI` rule). So a tuple held only by a sunk iterator, held only by a
sunk `enumerate`, sinks with them. A `NEWITER`'s sinkable stores are `FSTORE seqit.index` and
`FSTORE seqit.sequence`; `opt::mem` forwards a fresh iterator's sequence and index (0). A range
iterator's (kind 2) are `FSTORE rangeit.current` and `FSTORE rangeit.remaining`; `opt::mem`
forwards its step (1, never stored).

**Fused region outputs.** A Python fused region's output load (`XLOAD` of the call's result
block, §2.1 "Virtual outputs") counts as an allocation without stores: it sinks when nothing
but snapshots and its `PHI` reads it, a `PHI` pair only when both load the same output of the
same site with corresponding operands (equal or joined by a `PHI`). The exit's object is the
value computed again from the call's operands (`SunkKind::FusedInt`), which the assembler
allocates at each exit like a recipe's arguments; the sunk `XLOAD` keeps `RID_SINK` and emits
no code.

A private `NEWCELL` and its `cell.contents` stores can sink. A guard exit makes one
empty cell per allocation, then restores the stores before resuming, so aliases share
a binding and different calls do not. A real closure, a generic step that publishes the
cell, or a link that carries the cell needs its identity on trace: the cell stays real
and uses the normal fixed-size grant, with a collecting refill that retries the bytecode
on failure. An opaque reentrant or traceback-producing helper that publishes only the
pc/base cannot expose an unpublished cell: recording declines that path. `CALLG`, by
contrast, writes the bindings back before stepping. This changes no frame-slot or
bytecode representation.

A class call's instance (`record::calls::class_call`) sinks when its inlined `__init__` and
the rest of the trace only store into it and read it back: the recorder notes the
immutable inline capacity of its class. `opt::mem` forwards the initial `hdr.aux` counts
from that capacity and the allocation's bound count, `hdr.type` to its class (`KPTR`),
and an inline value read before
any store to `None` (below the bound count) or `UNBOUND` (a trailing field: the `NoDict`
shadow check), so the appends' guards fold away. `ISTORE` through `IREF alloc i` of a
`NEWOBJ` is a sunk store at any `i`: at or above the bound count it is an append, which the
recorder emits only behind its `used == i < limit` guard (contiguous, within the capacity).
The exit replays a sunk instance's inline stores in index order (`set_inline_value`
appends), then its field stores in order (the last `hdr.aux` store wins). An `ISTORE` through
`IREF alloc i` at or past the class's inline capacity is trailing field `i - capacity`
(`instance::set_field`): an exact `enumerate` over a list or tuple
(`record::calls::new_enumerate`) is a `NEWOBJ` of the `enumerate` class with its source in
field 0 and its count in field 1, so it sinks when the loop over it is unrolled.

**Allocations whose death is observable never sink.** An instance of a class with a finalizer
(`TypeFlags::HAS_FINALIZER`: its own or an inherited `__del__`) is registered for finalization
by its allocation (`alloc_object`, never inline), and its `__del__` must run once when it dies,
whether or not it escapes the trace. `class_call` therefore follows such a `NEWOBJ` with
`USE` of it: DCE keeps every `USE` (a store-class instruction) and the sink pass marks its
operand, so the allocation stays even when nothing else uses it. A class that gains `__del__`
later changes its version (and its subclasses'), which the recorder guards or depends on before
every `NEWOBJ`, so the trace is left and recorded again. `__class__` assignment needs the
object itself (a helper or step takes it), so the object has escaped and is real. The
`async_generator_asend` awaitable of `aiter_next` (`record::coro::new_asend`) gets no `USE`:
its `__del__` only warns about an awaitable never awaited, and the trace steps it (the step
withdraws it from finalization) when it sinks. Exception instances: jit.md §11 "Elided
exceptions". Generators and coroutines come from the `gen_new` helper (`CALLA`, kept by its
guard; never sunk) and register as the interpreter does.

An exit through snapshot `n` materialises every `SINK` entry's object, and every sunk
allocation reachable from them through stored values or a `NEWITER`'s sequence, once each
(`ir::sunk::sunk_objects(buf, n)` lists them, entries first, then nested ones breadth first,
`ir::sunk::is_sunk` tells a sunk allocation; each a `SunkObject { alloc, op, ty, class,
count, stores }` with the stores between the allocation and the snapshot's first instruction in
order, each `SunkStore { store, target: Field(f) | Item(k) | Inline(i), value }`):

1. allocate every object first, as the interpreter's own constructor for the kind would
   (`NEWTUPLE count` an exact tuple of `count` items, `NEWLIST count` an exact list of length
   `count`, `NEWOBJ class count` an instance of the `KOBJ` class with `count` inline slots,
   `NEWITER seq kind` an exact list (`kind` 0) or tuple (1) iterator; its sequence is set in
   step 2, before the stores, to the materialised object when `seq` is sunk; `NEWITER type 2`
   an exhausted `range_iterator` of step 1, `range::exhausted_iter`), keeping
   the objects rooted (a `RootRange` over a local array: allocation may collect, and the
   values still in registers and spill slots are covered by the conservative scan of the
   `ExitState` on the native stack);
2. replay each object's stores in order, boxing each value by its IR type from its register,
   spill slot or constant exactly like a restored slot (raw fields store the raw value); a
   value that is itself a sunk allocation stores the object step 1 made for it (cycles
   allowed);
3. run the write barrier on each object (its stores are initialising stores, but a later
   allocation of step 1 may have promoted it, docs/contracts/gc.md (b));
4. write the boxed objects into their slots with the other entries.

An exit in the loop body that restores the pre-roll allocation of a `PHI` pair (the previous
iteration's object) replays the pre-roll stores; the pass sinks such pairs only when the pre-roll
and body stores correspond and their values are equal or joined by `PHI`s, so those values hold
the previous iteration's. The reference interpreter implements exactly this (`interp::run` on a
`sink_tags` trace skips `RID_SINK` instructions and materialises `SINK` entries at exits and
before `CALLG`). The runtime does the same (`asm::snap` records `Loc::Sunk` entries and
`ExitSnapshot::sunk`, `exit::restore` materialises them); the pass runs (`opt::sink::ENABLED`).

One limit holds: no allocation sinks if it is a value of any `CALLG`'s snapshot (the pass marks
those entries: the backend writes the frame back before the step and cannot materialise there).

A side trace may start from an exit whose snapshot has `SINK` entries. Its head (both
backends' `head_unsink`) first calls `x2_jit_unsink_handler` with the parent trace and exit
numbers: the handler saves every register into an `ExitState` below the spill base, and
`exit::x2_jit_unsink` materialises the exit's sunk objects exactly as an exit does (steps 1-3,
rooted, the parent's other values covered by the conservative scan of that state) and stores
each into its slot; the handler restores the registers and the head then stores the other
values. That call is the head's only GC point, and no slot is written before it, so no stored
value above the loop frame's top can be cleared by a collection before the side trace loads it.
When an allocation fails the handler takes the parent exit instead (`x2_jit_exit`, which raises
`MemoryError` if materialising fails again) and leaves the trace with its word. The side trace
sees real objects in those slots. A fast exit block of a snapshot with sunk objects (none
inside inlined frames, none as a generator marker's object or image slot: `compile.rs`) makes
the same call after its slow-path checks (hot count, poll, wide ranges) and before its barrier
checks (the call may collect), then writes the other values and stores and keeps its tail, so
a step-B side trace of a mid-body generator exit is still entered from it.

### 5.7 Inlined Python calls (recorder, ADR 0063)

A `CALL`/`CALL_METHOD` of an exact Python function on the exact-arity path is recorded into
the callee (LuaJIT `lj_record_call`/`lj_record_ret`). `record::calls` resolves
the callee, guards its identity (`EQ` against its `KOBJ`) and binds the parameters into the
slot map at `window..window+nargs` (receiver, defaults as `enter_exact` writes them). It then
calls `Recorder::push_frame(function, window, nargs)`, which:

- checks the fast arity, `OPTIMIZED` code, live sets, the inline depth (at most 8) and
  recursion (at most 2 frames of one function, the loop frame included);
- pushes the callee frame: base slot = the caller's base + `window`, `ret_dst` = A, resume
  pc = the call's next instruction, `FrameInfo` flags 0 and `nargs`;
- widens `Finished::max_top` (callee base + frame size + 4 header words) and
  `Finished::max_frames`.

The engine checks both at trace entry, with the snapshots' extents: stack room and
`th.depth + max_frames <= recursion_limit`. That makes the interpreter's per-call
`RecursionError` and stack checks unnecessary inside the trace.

Inside the callee:

- `ENTER` sets locals `clear_start..nlocals` to `KVAL(UNBOUND)`.
- Every slot it reads has a ref (an inlined frame is never in memory while the trace runs),
  so an `SLOAD` there aborts the recording.
- `CALLG` aborts.
- An anchor or a backward jump aborts (`inner loop`).
- `RETURN`/`RETURN_NONE` pops the frame: the callee's slots leave the slot map and the
  caller's `ret_dst` takes the value. A `RETURN` in the loop frame still aborts.

Functions the interpreter runs above the current frame's top (`frame::enter_py_above`:
property getters and setters, special methods) are inlined through
`Recorder::push_above_frame(function, args, AboveResult::Write(a) | Discard)`. The frame's base
is the caller's top (`max(framesize, nargs)`) plus the 4 header words, and its parameters are
the given refs. `RETURN` writes `R[a]` of the caller, or drops the result. A `Discard` frame's
marker carries `CONT_DISCARD | FRAME_CONT`, so exits rebuild it as the interpreter's
`CONT_DISCARD` frame.
A `JS_GET_PROP` of a plain object's own accessor whose getter is a JS function of `this`
alone (`js_runtime::own_js_getter`: `Object.defineProperty` and literal getters) enters
that getter above in the interpreter too. The trace calls `js_dict_getter(object, bits, name)`
(the trained entry and descriptor layout, caches.md "Own properties of described dicts"), or
`js_own_getter(object, name)` for a table without a literal layout, at every execution,
guards the getter's identity and inlines it with the object as `this`, so objects sharing one
getter share the trace.
An operator whose first protocol step is a Python special method (`vm::dunder::operator_step`,
the step `dunder::start` would push: binary, in-place, and value-producing comparisons) is
inlined as that `CONT_OPERATOR` frame (`AboveResult::Operator { dst, flags, a, b }`):
- the base is the caller's top + 2 saved words + 4, and the saved words are the operands;
- the marker carries the frame's `flags | FRAME_CONT`;
- its `RETURN` guards `NE result, KVAL(NotImplemented)`. The guard's exit re-runs the
  `RETURN` in the rebuilt frame, whose continuation goes on with the protocol (the reflected
  method, `TypeError`), so no method runs twice.

A class call `C(args)` whose `__init__` is an exact Python function is inlined as the
interpreter's `frame::enter_cont_init` frame. `calls` allocates the instance (`NEWOBJ`),
binds `(instance, args...)` at `window` = the call's B + 2, and calls
`Recorder::push_init_frame(init, window, nargs, instance)`. The frame's marker carries
`CONT_INIT | FRAME_CONT`. Every snapshot inside it lists the two saved words below its header:
`window - 6` = `None` and `window - 5` = the instance. Its `RETURN` guards a `None` result (on
failure the exit re-runs the `RETURN`, which raises the interpreter's `TypeError`), and the
caller's A then receives the instance.

Snapshots inside inlined frames follow §5.2. The loop frame's changed live slots come first.
Then, per inlined frame, outermost first, come its marker (`SnapEntry::frame(base_slot,
KOBJ func, ret_dst)` + `FrameData(resume, 0, nargs)`) and its changed live slots. A caller's
slots are those below its callee's header that are live at its resume pc, `ret_dst`
excluded. `depth` = the number of markers; `topslot` covers the innermost frame's live top.
Exit restore (§5.3) and the backends' `ExitSnapshot.frames` already implement the rest. The
loop optimiser copies markers unchanged and completes only the loop frame from the loop
snapshot.

### 5.8 Inlined generator frames (recorder)

An `ITER_NEXT` over an exact generator suspended at a known resume pc can be recorded
*through* the generator's body: from its resume pc to its next `YIELD`, inside the consumer's
trace. The generator frame is never on the value stack while the trace runs. Its slots live in
the object's heap image, and `vm::generator::suspend` defines the object's state at every
`YIELD`.

**Recording** (`Recorder::push_gen_frame(g, value)`, called by `iter::iter_next` after
`access::gen_frame_guards`: exact `generator`, `gen.state == 1`, code identity, `gen.pc == K32`,
`gen.send_slot == K32` as recorded):

- **When.** Only from a frame of depth 0 (the loop frame) or another generator body. Python
  calls inside the body are inlined as function frames above it (ADR 0117, running snapshots
  below); `CALLG` aborts the frame. A helper that may raise (`ERRCHK`) is recorded in the
  body itself too: its snapshot is a running snapshot without function frames (a raise exit
  pushes the bodies and unwinds in the innermost), except inside an inlined consumer or an
  elided raise's handler, which end the recording. An abort inside the body ends the recording
  (the step would otherwise be a nested activation).
- **Slots.** A read of image slot `i` that the slot map has no ref for is
  `ALOAD (AREF (FREF g gen.image) KI64 i)` (`access::gen_slot`), typed by an `UNBOX` guard.
  Writes stay in the slot map. The body's backward jumps (the generator's own loop) are
  followed, at most `LOOP_UNROLL` of them.
- **`YIELD`** (`access::gen_suspend`):
  - stores the image slots live at the resume pc that the body changed (`ASTORE`s), then
    `gen.pc`, `gen.yield_pc`, `gen.image_top`, `gen.send_slot` = the `YIELD`'s `B` (the slot
    the next resume writes the sent value into, as `vm::generator::suspend` sets it) and
    `gen.state = 1`;
  - `OBAR g` covers the heap stores, since the image belongs to an older object;
  - pops the frame and writes the yielded value to the `ITER_NEXT`'s A.
- **Alias class.** Image accesses are `ALOAD`/`ASTORE` through `AREF`s based on
  `FREF g gen.image`, one alias class per generator ref. They never alias frame slots
  (`SLOAD`) or other objects' items.
- **Exhaustion and exceptions.** A different path inside the body (its `RETURN`, a raise) is a
  guard exit. The recorded iteration always reaches a `YIELD`.

**Snapshots inside the body.** These come after the consumer frame's entries.

- **Marker.** A *generator marker* (two words):
  - word 1 = `SnapEntry::new(0, g, FRAME | GEN)`, where `g` is the generator object's ref and
    `GEN` = 0x08 is a new `SnapEntry` flag;
  - word 2 = `FrameData(resume, 0, image_top)`, where `resume` is the consumer's `ITER_NEXT`
    pc (re-executed after the exit) and `image_top` is the live top of the body at the
    snapshot pc.
- **Entries.** The value entries after it give image slot numbers (not loop-BASE slots): the
  body's changed slots live at the snapshot pc.
- **Snapshot fields.** `pc` is the exit pc in the generator's code. `depth` does not count a
  generator marker.

**Restore** (`exit::restore`). For a generator marker with object `g`:

1. Write each following value entry into `g`'s image slot, run the write barrier on `g`, and
   raise `gen.image_top` to at least word 2's `image_top`.
2. Set `gen.pc = snapshot.pc` and `gen.yield_pc = snapshot.pc`; `gen.send_slot = NO_SEND_SLOT`,
   so the resume writes no sent value; `gen.state` stays `Suspended`. In effect, a synthetic
   suspension at the exit pc.
3. Publish `th.pc` = the consumer's code at word 2's `resume`, and `th.base` = the consumer's
   BASE. No stack frame is pushed and `th.depth` does not change.

The interpreter then re-executes the `ITER_NEXT`, which resumes the generator at the exit pc
with exactly the state the trace had.

**Nested generator frames.** A snapshot may hold several generator markers
`G1 … Gk`, after any function frame markers. `G(i+1)` is the generator that `Gi`'s body
consumes (`ITER_NEXT` or the `SEND` of `yield from`). Value entries belong to the closest
marker before them (verifier, `interp::Exit::generators`). Restore applies steps 1 and 2 to
every marker, with step 2's pc changed for every generator but the innermost:
`Gi.pc = Gi.yield_pc = G(i+1)`'s word-2 `resume`. That is the consuming instruction in `Gi`'s
code, re-executed when `Gi` resumes. `Gk` gets `snapshot.pc` as before. Step 3 uses `G1`'s
`resume`. Each `Gi` must hold the iterator `G(i+1)` in the image slot its consuming instruction
reads; the snapshot carries that slot like any other live slot. `depth` counts no generator
marker. The image entries of a snapshot an exit can leave through never sink (`opt::sink`;
an untaken snapshot's may: no exit reads them, §11.4), and a `CALLG` snapshot never has a
generator marker (`CALLG` aborts a generator frame). The loop optimiser merges the loop snapshot's entries
into body snapshots up to a generator marker, and copies the marker and its entries as they are.

**Policy flags.** `SNAP_DICT_GET_MISS` (0x02), `SNAP_DECLINED` (0x08) and `SNAP_SPECULATED`
(0x80) change nothing about what an exit restores; they tell the engine what hot exits through
the snapshot mean (`ExitSnapshot::dict_get_miss`, `ExitSnapshot::declined`,
`ExitSnapshot::speculated`; jit.md §10.5, §11 "Speculated divisors"). `SNAP_DECLINED` is the
own snapshot of a guard that a helper whose `MISSING` only means "declined these inputs" (the
allocating and building helpers, `js_new_error`, `js_new_receiver`) did not decline
(`Recorder::guard_accepted`). The loop optimiser copies them with the snapshot.

**Running snapshots (ADR 0117).** A snapshot taken inside a function frame the trace inlined
above inlined generator bodies has the flag `SNAP_GEN_RUNNING` (0x04) and the layout
`[stores] [loop-frame entries] G1 [image entries] … Gk [image entries] F1 [stack entries] … Fn
[stack entries]`: generator markers first, then the function frame markers of the frames above
the innermost body, whose value entries are value-stack slots relative to the loop BASE again
(bounded by `topslot`). Every generator marker (both layouts) carries its consumer: word 1's
`aux` is the consuming instruction's A (`SnapEntry::consumed_generator`), word 2's flags are
the `FrameInfo` flags of the `GEN` frame that instruction's resume pushes (`SEND` 0,
`ITER_NEXT` `INFO_ITER_RESUMER`, a `next(g)` `CALL` or a Python `g.__next__()`/`g.send(x)`
`CALL_METHOD` `INFO_CALL_RESUMER`, a JS `g.next()`/`g.next(v)` `CALL_METHOD` that plus
`INFO_JS_NEXT`, all but `SEND` plus `INFO_ITER_WIDE` after a `WIDE` prefix); suspended
snapshots ignore both, and the dump prints them as `G:ref/resume/top/A/flags` when not 0.
`Gi`'s frame base is its consumer's base plus the consumer's frame size plus
`FRAME_HEADER_SLOTS`; `F1`'s base is `Gk`'s plus the call window. `depth` counts both kinds of
marker; `topslot` covers the innermost frame's live top and every generator frame's extent.
Restore: images as step 1 above (each record's top is the body's live top at its call or
consuming instruction), then, outermost first, each generator pushed as the running `GEN`
frame its consumer's resume pushes (`vm::generator::push_traced`, `ret` = the word after the
consuming instruction), then the stack entries, the `F` headers above `Gk`'s frame,
`th.depth += n`, the resume point in the innermost `F`. Only the Rust restore handles them (no
fast exit block); the engine records no side trace from them. An `ERRCHK` in the innermost
body itself takes the running layout with no `F` markers (`depth` = `k`, `topslot` covering
`Gk`'s frame extent): the raise exit pushes the generators and the interpreter unwinds from
the exit pc in `Gk`'s frame, through the body's handlers and out of the `GEN` frames to their
consumers as an interpreted raise would. A raise snapshot lists the innermost body's whole
frame (its image top is the code's frame size), and every image's entries run up to its
top, an inlined call's window included: an exit raises the object's image top, and a fresh
object's image above its old top is unwritten memory.

**Task-step coroutines (ADR 0121).** An asyncio task step's coroutine, resumed by the
`CALL_EX` of `Context.run(step)` (`calls::task_step`), is the one generator body that may
sit above inlined function frames: its suspended snapshots have the function markers first
and the generator markers after them (`depth` = the function markers; `topslot` the
consuming frame's extent at its `CALL_EX`), the marker's flags are `INFO_TASK_RESUMER`, and
the `CALL_EX`'s saved register (`vm::generator::task_saved_slot`, the context before the
step) is always listed. `exit::restore` writes the frames, suspends the bodies, undoes the
step (`TaskStepHooks::abandon`: `leave_task`, the context's exit) and resumes at the
`CALL_EX` in the innermost function frame (or the loop frame), which steps the task again;
such snapshots get no fast exit block and seed no side trace. Calls and raising helpers in
such a body stay refused.

**Native consumers** (`sum`, `any`/`all`, `min`/`max`, `list`, `tuple`, `set`, `dict`,
`sorted`, `''.join` over a generator): `generator::consume` runs the generator's frame in a
nested driver, and in that frame each `YIELD` hands the item to the sink and continues at the
resume pc (`INFO_FEED_RESUMER`). So the generator's own loop is an ordinary loop that gets hot
and is recorded as a root loop trace.

- **Entry guard.** The frame's `FrameInfo` has `INFO_FEED_RESUMER` (`iter::guard_fed`, an
  entry guard on snapshot 0).
- **`YIELD`** (`iter::feed_yield`). Exact integer items can be added directly to an active
  signed-64-bit `sum` accumulator. Its address is stable for the feed; its mode is not.
  The mode and overflow guards precede the sole store, so an exit retries the same item
  exactly once, including when it promotes the sum to i128. Float sums use two-sum:
  `EQ error, error` guards the rounding correction before either accumulator store. If
  reconstructing a summand overflows even though the sum is finite, this guard exits on
  the `YIELD` and the builtin's magnitude-ordered Neumaier step takes the item instead.
  Otherwise, for an item not added directly, `feed_traced` offers it and `EQ result, KVAL(True)`
  guards acceptance. The send slot becomes `None`.
- **On a declined, stopped or failed offer** the trace exits and re-executes the `YIELD` in the
  interpreter. `suspend` then finishes the feed exactly as it does without traces: a parked
  sink error surfaces in the consumer, and an ended feed suspends the generator.

### 5.9 Side traces that inherit inlined frames

**Function frames (patched side traces).** A side trace may start from a parent exit whose
snapshot has function frame markers (§5.7). It continues inside the innermost inlined frame,
and the frames stay virtual: no frame is pushed at the head. The parent's `BASE` (the loop
frame's) stays the side trace's `BASE`, so slot numbers mean the same thing in both traces.

- **Head (`Backend::head`, arm64 and x64).** The head stores every value entry of the
  parent snapshot into its slot, boxed and relative to `BASE`, inlined frames' slots included.
  That is restore step 1 and nothing else: no frame headers, no `th.pc`/`th.base`/`th.depth`.
  It still refuses `SINK` and `i64` entries (the engine does not record such exits).
- **Recording (`seed_frames`).**
  - The frame stack is seeded from the parent's markers, outermost first. Each frame has the
    same function `KOBJ`, base slot, `ret_dst` and `FrameData`.
  - Every snapshot repeats the live markers unchanged, so `depth` counts them.
  - A `RETURN` pops an inherited frame like one the trace pushed itself.
  - At a function-frame guard exit, the parent's restore entries prove constants and
    raw boxing types in the virtual frames. The child roots constants and reads typed
    slots with unchecked `SLOAD_PARENT` before the first collection point. Slots
    sharing a GPR and boxing type may share the loaded value. Wide and sunk values do
    not use this rule. The head still writes the boxed values and snapshots still
    reconstruct the virtual frames; an interpreter observation is never proof.
  - The recorder's `max_top`/`max_frames` include the seeded frames.
  - The parent's exit also lists the loop-frame slots whose type its own checked loads or
    restore entries fixed (`ExitSnapshot::typed`; none when the parent calls Python). A
    `BoxType::I32` entry (or inherited `SLOAD_I32` load) records `IrType::I32`, so the child's
    first loads of that slot (including `get_val` moves/call arguments and `seed_parent_values`)
    emit unchecked `SLOAD_PARENT | SLOAD_I32` of type `INT`, until its first `CALLG` or
    collecting publication, which may change the frame under it: the side trace skips both the
    type check and 47-bit overflow guards that `i32` bounds already rule out.
- **Room.** A patched side trace is entered by a branch from its parent's exit, so no entry
  check of its own runs. Installing it must widen the room check of its root trace, and so of
  every entry into the tree, to cover the side trace's `max_top` and `max_frames`. The engine
  does this.
- **Ends.** Closes and links happen only in the loop frame. An inherited frame that reaches an
  anchor records through it. `CALLG` stays refused in every inlined frame.

**Generator frames (seeded side traces, step C).** An exit whose snapshot has generator markers
(§5.8) and no `SINK` or `i64` entry is patched to a side trace that continues inside the
generator bodies. Refused exits (sunk or wide entries) keep step B: full restore, then the
engine enters a side trace recorded from the consumer's `ITER_NEXT`/`SEND` at the next entry
attempt (`redirect`). Details are in jit.md §11 "Side traces inside generator bodies".

- **Head.** For each marker, restore step 1 only, in this order:
  1. raise `gen.image_top` to word 2's `image_top`;
  2. store the marker's image entries, boxed;
  3. run the write barrier on the generator.

  Function-frame value entries are stored as above. Steps 2–3 never run at the head
  (`gen.pc`, `gen.yield_pc`, state, `send_slot`, `th.*`), so the generators stay suspended
  exactly as the parent left them.
- **Recording.**
  - `G1` is `SLOAD` (`SLOAD_PARENT`, typed `obj`, unguarded) of the loop-frame slot `B` of
    the consumer's `ITER_NEXT`/`SEND` at `G1`'s `resume`.
  - `G(i+1)` is `ALOAD (AREF (FREF Gi gen.image) KI64 b)` typed `obj`, guarded on snapshot 0,
    where `b` is the `B` slot of `Gi`'s consuming instruction at `G(i+1)`'s `resume`. It is
    read after the head's stores.
  - Every body slot is read from its image (`gen_slot`).
  - Every snapshot repeats the live markers with the parent's word 2. So an exit of the side
    trace performs the full §5.8 restore, steps 1–3, and the side trace's own `YIELD`
    suspends the generator as in a root trace.
- **Ends.** As for function frames (only the tail exit while a generator is live). `CALLG`
  stays forbidden in generator bodies.

The existing verifier rules cover the marker invariants: functions are `KOBJ` funcs,
generators are heap refs defined before the snapshot, generator markers are innermost,
`depth` equals the number of function markers, and image entries are not bounded by
`topslot`.

### 5.10 Deferred stores (`opt::defer`)

A loop that repeats a store into an object living across the loop keeps the value in a
register and leaves the store to its exits. The cases are a range iterator's `current` and
`remaining`, an attribute updated in place (`p.x += …`), and a dict value at a guarded,
constant word offset in the receiver or its entries buffer.

**When.** `opt::defer::defer_stores(buf)` runs after loop optimisation, narrowing and sinking
(`record::Recorder::close`). A location qualifies when all of these hold:
- it is a field (`FSTORE` through `FREF o f`), an inline value (`ISTORE` through `IREF o i`),
  or a dict value (`ASTORE` through `AREF (FLOAD o dict.entries) w` for an ordinary entry,
  or `AREF (FREF o dict.inline_values) i` for a shaped slot);
- the trace stores to it on both sides of `LOOP`: the pre-roll's last store is of `v0` and the
  body's last of `v1`, with `PHI v0 v1` (or `v0 == v1`); `s0` is the first store of all (a
  location stored several times per iteration, `b.vx -= …` once per partner, defers all of
  them); at most `MAX_DEFERRED` = 32 locations per trace;
- `o` is a constant, or a pre-roll value that is neither a `PHI` nor an allocation;
- no guard between a deferred store and the next snapshot can exit using the snapshot from
  before the store: the same exit cannot replay both the old and new memory state;
- nothing after `s0` may observe the location: no `CALLL`/`CALLA`/`CALLS`/`CALLG` (a `CALLL` of
  a helper that reads only set and immutable memory, `Effects::LOAD_SET`, observes only a set's
  field), no load
  or other store that `opt::mem::alias` cannot separate from it, and no allocation
  (`NEWTUPLE`/`NEWLIST`/`NEWOBJ`/`NEWITER`, sunk or not);
- no snapshot after `s0` has a `SINK` or `i64` entry (`ir::sunk::exit_allocates`: such an exit
  allocates while it restores).

An inline value that every one of these stores gives a `flt` is exempt from the last two
conditions' allocations (calls still observe it): see the GC rule below.

Two more rules of the pass:
- *Identity guards.* The pass runs in register mode, where `opt::mem` cannot walk the `NE`
  chain, so it collects the trace's guards `NE a b` on heap refs itself: an access to the same
  field or inline value of another object does not observe the location from such a guard on
  (the refs are SSA values; §5.5 "Identity guards").
- *Body only.* When something between `s0` and `LOOP` does observe the location (typically a
  load of another object's attribute that comes before the guard telling the two apart), the
  pre-roll's stores stay and only the body's are deferred: the conditions above are then
  asked from `LOOP` on, `s0` is the body's first store, and the entries go to the snapshots
  from the one at `LOOP` on, with `v0` (the `PHI`'s current value) up to the body's first
  store.

**GC safety (the rule).** While a store is deferred, nothing in the trace can collect: every
collection point (allocation, `CALLA`/`CALLS`/`CALLG`) is refused after `s0`, and `POLL` only
exits. Every exit carrying deferred stores also allocates nothing before writing them. So the
collector never traces an object whose memory lacks a pending store. That covers both kinds
of field the collector consults, counts like `list.len`, `hdr.aux` or `gen.image_top`, and
reference fields, so no per-field `collector_reads` classification is needed. The one class
of pending store a collection may meet is a float into an inline value (and a generator image
store, §11.4): memory keeps the older value, a valid `Value` the non-moving collector traces
as it would have before the trace ran (at worst an object stays alive one collection longer),
no Python code runs inside a collection (finalizers are queued, gc.md (d)), no other thread
runs Python while this one allocates (the GIL stays held through an allocation and its
collection: free-threading must revisit this rule), and a float needs no barrier. So such a
location defers past allocations and through exits that materialise sunk objects (the virtual
range iterators of a flattened loop nest).
- **Values stay rooted.** A deferred reference value is a snapshot entry, so it lives in a
  register or spill slot that the conservative native-stack scan covers until the exit.
- **No barrier is missed.** The exit, or a side trace's head, writes the store and then runs
  the write barrier on the object. No collection can fall between the skipped store and that
  barrier. A store whose object or value is sunk (`StoreRecord::names_sunk`) is made after
  that object is materialised and rooted: by `exit::restore`, and for a side trace by the
  head's unsink call (`exit::x2_jit_unsink`, with its barrier); the head's machine code makes
  the others.

The verifier enforces all of this (`check_deferred_stores`): no `CALLL`/`CALLA`/`CALLS`/`CALLG`
(but a `LOAD_SET` reader when no deferred store writes a set's field, checked against the
call table) and no allocation after the earliest deferred field or inline store, and no allocating entry
(a `SINK` entry, an `i64` entry, a store of a sunk value) in a snapshot that carries one.
Generator image stores (§11.4) and inline values stored only floats are the relaxation: they
may stay pending across collections, so after the earliest only calls are refused. The x2-w17…w20 bug deferred `list.len` (`out.append((i, i + 1))`)
past a `NEWTUPLE`; the entry.rs test `allocations_in_traces_survive_collections` caught it.

**What changes.**
- All the location's stores get `r = RID_SINK` and emit no code. The buffer enters register mode
  (`sink_tags`) if sinking has not already put it there.
- Every snapshot whose first instruction comes after `s0` gets a *deferred-store entry* at the
  front of its map. Its value is that of the last store before the snapshot (in the body up
  to the body's first store that is `v0`: the `PHI`'s current value).
- Barriers stay on the trace. Restoring a raw list length or dict mutation counter on exit
  must not upgrade a recorded item card to a whole-owner scan.

**Entry.** `SnapEntry::store(object, target, value)`:
- flag `STORE` (0x10);
- `value` in the ref bits;
- `target` in the slot bits (`StoreTarget::Field(id)`, `Inline(i)` = bit 16 | i, or
  `Image(k)` = bit 17 | k for generator image slot `k` (§11.4), `DictWord(w)` = bit 18 | w
  for an ordinary entry, or `DictInline(i)` = bit 19 | i for a shaped slot);
- `object` in the aux bits;
- flag `SINK` when the value is a sunk allocation (only an `Image` store's, always).

Text form: `S0005.rangeit.current=0012`, `S0002#0=0013`, `S0042@4=0293~`. Deferred-store entries come before
every other entry, at most one per location. They never appear in a `SNAP_SYNC` or `CALLG`
snapshot (verifier).

**Exits (the runtime, arm64 and x64).**
- An exit through a snapshot with deferred-store entries first writes each value into its
  object, exactly as the store would have:
  - into a `Value` field, an inline value, or a dict value word: boxed by its IR type.
    `DictWord` loads the entries pointer and writes word `w` of that buffer; `DictInline`
    writes slot `i` directly in the receiver, without dereferencing an entries pointer;
  - into a raw field: raw.

  The object is never a sunk allocation. The value is one only for an image store (§11.4):
  the exit materialises it with the snapshot's other sunk objects first (`ExitSnapshot::sunk`,
  `Loc::Sunk`), then writes it into the generator's image slot (`SunkTarget::Item(k)` of a
  `StoreRecord`) and runs the barrier; a side trace's head leaves such a store to its unsink
  call. Deferral needs a `LOOP`, so link, uprec and downrec tails never see these entries.
- It then runs the write barrier on the object, and only after that restores the slots.
- The snapshot allocation keeps each entry's object and value alive (registers or spill slots,
  or constants).
- A side trace's `head` performs its parent exit's deferred stores the same way, before
  anything else.
- Fast exit blocks must perform them too, or such snapshots must take the exit handler.

The reference interpreter does exactly this (`interp` exits, `deferred_store`).

### 5.11 Side traces that inherit sunk objects (`ir::inherit`, LuaJIT `snap_replay`)

A side trace entered through its parent exit's head (compile.rs `head_parent`: no generator
markers, or a seeded step-C start) inherits the exit's sunk objects instead of having the head
materialise them, when `ir::inherit::plan(exit)` accepts the exit: every sunk object an exact
tuple, list or list/tuple iterator whose replayed stores are items or `seqit.*` fields, or a
closure (`NEWFUNC`, replayed with its code and spec constants, which the recording roots, and
its parent and window values, each a boxed value or an object), no wide int anywhere in the exit, no generator object or image slot entry naming a sunk object,
every delayed store that names one a generator image store of it (§11.4), no cycle among the
objects. The recorder (`record::inherit`) sets `IrBuf::inherits`; the head then skips its
unsink call and writes `ir::inherit::inherit_entries(exit)` as slot entries, after its room
check: the values the objects are made of (each with its exit boxing; a delayed store's
generator boxed as an `obj`) into inherit slots `top`, `top + 1`, … above the exit's top.
Raw field values are constants of the record and need no slot.

The side trace's IR, before anything that may collect:
1. Unchecked `SLOAD`s (flags `PARENT | INHERIT`) of the inherit slots: `val` for items and `Value`
   fields, `tuple`/`list` for an iterator's sequence, `obj` for a generator, the exit's object
   type (else `val`) for a closure's parent and window values. A collection or
   call refills the stack above the loop frame's top (§6.2), so these loads come first. The
   head writes the inherit slots without raising `th.high_water`; each collection clears
   the margin above the mark that covers them (`ExitSnapshot::head_extent`,
   `JitEngine::stack_margin`, gc.md "G1 and the high-water mark"); debug builds check the
   loads' order (`ir::verify::verify_inherit_loads`). These scratch slots are not frame
   bindings. A later inlined frame may reuse the same indices without having to restore
   the scratch values in its snapshots.
2. The **first copy**: each object allocated after the objects it stores or iterates, its
   stores right after it. The slot map names it in the slots whose exit entry was the object.
   These instructions publish snapshot 0's root pc (`ir::snap::published_pc`): the side trace
   may start inside inlined frames, whose own pc is not the loop frame's.
3. **Snapshot 0** at the exit pc, its map led by `S g@k=v~` entries for the exit's delayed image
   stores of the first copy.
4. The **second copy** (same instructions; its allocations' snapshot is snapshot 0), then the
   delayed image stores made for real (`ASTORE` through `gen.image` + `OBAR`); the slot map
   names the second copy from here on.
5. A snapshot at the exit pc again, under which the recording continues.

*Proof.* Only snapshot 0's entries and stores into first-copy objects name the first copy (the
slot map moves to the second copy before any other snapshot), so the sink pass removes every
first-copy allocation: no instruction runs before snapshot 0 that could exit or collect, and
the verifier accepts a sunk allocation without a snapshot. An exit through snapshot 0 (only the
second copy's allocation guards and stores precede snapshot 1) materialises the first copy from
the inherit loads, which hold the parent's values, writes the image stores and restores the
slots: exactly the parent exit's restore, so the interpreter resumes at the exit pc with the
state the parent left. Past snapshot 0 the second copy is a fresh object with the same contents
and the image holds it, so every later read sees what the materialising head would have built;
no object identity is lost, since the parent's objects never existed in the heap. Snapshot 0's
image entries stand for a store made right after it with no call in between, so they are
pending only until it (verifier: `image_made_later`). The second copy sinks when it does not
escape.

Tests: `ir::inherit` (plans, refusals; differential through the reference interpreter against
a side trace whose head materialised the objects, including an exit through snapshot 0 when
the second copy's allocation fails).

### 5.12 Paired square roots and divisions (`opt::pair`, ADR 0171)

A processor's divider runs one scalar `sqrtsd`/`divsd` at a time, but both lanes of a
`sqrtpd`/`divpd` in about the time of one. `opt::pair::pair(buf)` (after narrowing, before
sinking: the buffer still has its chains) replaces two `FPMATH sqrt` by one `FSQRT2` and two
`flt` `DIV` by one `FDIV2`, each followed by the `FHI` that yields the second result
(§3.1, ops 83 to 85). `X2_JIT_NOPAIR` turns the pass off.

**Which.** Two operations `A` and `B` of one kind, `B` later, in the same part of the trace
(the pre-roll up to `LOOP`, or the body up to its `PHI`s; all of a trace without a loop),
neither with a guard flag. `B` must not depend on `A`. What `B` is computed from must be
available at the pair's place: each operand is a constant, comes before the place, or is
computed by a *chain* of at most `MAX_CHAIN` (24) instructions that can move there, which are
`ADD`/`SUB`/`MUL`/`DIV`/`NEG`/`ABS`/`MIN`/`MAX`/`FPMATH`/`MULERR` of type `flt` without a guard
flag whose own operands are available in the same way. The partner of `A` is the nearest
later operation for which this holds, at most `MAX_SPAN` (640) instructions from the place.

**Where.** A pair stands where its `A` stood, `B`'s chain moved in front of it, or gathers
behind the previous pair of its kind when `A`'s chain can move there too. A division pair
that depends on packed square roots can instead follow their latest producer's `FHI`, never
before the previous division pair. This lets completed roots and their inputs die before
the next independent roots; unrelated loads, guards and calls do not move. Gathering keeps
independent divider work early, before consumers of its results fill the processor's scheduler.

**What stays.** Only the chains and the two operations move, and only upwards (but across
guards, below); every other
instruction keeps its order. `IrBuf::reorder` renumbers: the operands, the snapshot entries
and range bounds follow the map, and each snapshot starts right behind the instructions that
came before it, so every guard keeps its place among the guards, its snapshot, and what that
snapshot restores. The values are the same bits (IEEE square root and division are correctly
rounded in each lane). A moved instruction or `B` may now run before a guard that used to
come first (`UGE x 0.0` before `sqrt(x)`, `NE y 0.0` before `x / y`): it cannot trap
(floating-point exceptions are masked), its only effect is its value, and nothing reads that
value before the guard has passed; a failing guard exits as before and the interpreter raises
`ValueError` or `ZeroDivisionError`.

**Across guards** (`opt::pair::across`). When no later operation's chain can move up (its
dividend is loaded or its divisor computed behind a guard, as in the next copy of a
strip-unrolled loop body), `A` moves down to the nearest later operation `B` of its kind that
does not read it, together with every instruction between them that reads `A` (each a float
operation without a guard, such as the copy's reduction `t + q`, at most `MAX_CHAIN`), placed
right behind the pair's `FHI` in their order. The guards between them can then no longer exit
with a state that holds those values: every snapshot from the one `A` ran under (`S`) to the
last one, up to `B`'s, that names a moved value is redirected to `S`
(`IrBuf::replay_snapshot_ranges`, keeping numbers and boundaries); each snapshot then starts
at the first instruction at or after its old start that did not move. Such an exit resumes
before `A` with nothing done since, and the interpreter runs those instructions again. This
requires that nothing from `S`'s start to the end of the last redirected snapshot has an
effect (only guard, pure, address, load and constant instructions, `NOP`, and `LOOP` where
`S` is the loop snapshot) and that no redirected snapshot carries a flag but `SNAP_BRANCH`. A
second-lane guard failing (the loop's bound in the second copy) thus leaves the first lane
undone; the interpreter redoes it. Sums keep their order: `(t + q0) + q1` from the pair's
first lane, then its second. `opt::pair::ACROSS_GUARDS` turns this off on Apple's AArch64
cores, which divide a scalar `f64` per cycle: there the lane moves cost more than they save.

On AArch64, identical operands of a packed division can be broadcast to both lanes with
`dup`. Expensive scalar FP constants (at least two integer immediate instructions plus an
`fmov`) can be rematerialized with one PC-relative `ldr dN`. Their exact bits are stored
once in aligned literal data after the exit stubs. Constants beyond literal load range
use the normal immediate sequence; no rounding or reassociation is introduced.

**The verifier** requires `FSQRT2` on two `flt`, `FDIV2` on two `CARG`s of `flt`, and `FHI`
to directly follow the paired operation it names.

### 5.13 Late typed-array map & bounded SLP vectorization (`opt::vector`)

Enabled by default (`X2_JIT_VEC`, disable with `X2_JIT_VEC=0` or `-vec`) on AArch64 and x86-64 root loop traces (`AnchorKind::Loop`, no parent,
`Link::Loop`, not a replacement). No new IR opcode or snapshot format is added: `opt::vector::plan_map`
inspects the final scalar IR read-only at `asm::assemble` before register allocation.

A plan requires one `LOOP`, one terminal `POLL`, one raw `i64` `PHI(left, advance)`, no other
carried state, no `RENAME` or sunk body tags, 0–2 read streams and 1 write stream of the same
element width — either `Float64Array` (`f64x2x2`, VF=2 IC=2, `AREF` scale 8, `XLOAD.flt #3`)
or `Int32Array`/`Uint32Array` (`w32x4`, VF=4 IC=1, `ADD.ptr (BSHL idx 2)`, `XLOAD.{i32|u32} #2`)
— each matching the exact `first = ADD.ptr (FLOAD (FLOAD v jsta.cell) backing.data) (FLOAD v jsta.byte_offset)`
graph with no calls, allocations, barriers, atomics or unrelated stores between the earliest
view load and `LOOP`. Across strip size `S ∈ {1, 2, 3, 4}`, every copy must share an identical
DAG (≤16 nodes, ≤2 invariant uniform scalars): unguarded `FLT ADD/SUB/MUL` in exact operand
order for `f64x2x2`, or low-32 wrapping `ADD`/`SUB`/`MUL`/`BAND`/`BOR`/`BXOR`/`BNOT`/`NEG`,
fixed immediate shifts `0..=31` (`BSHL`, `BSAR` only when `opt::narrow::WordDemand` proves
`I32`, `BSHR` only when `U32`), transparent unguarded 32↔64 `CONV`s, and optional materialized
`i + lane` ramp (`w32x4` only). Body guards must form a complete pre-test (`0..S-1`) or
post-test (`1..S`) set against one invariant `i64` limit `n` (or single-view pre-test `ABC`s),
with clean `POLL` (`pc == header`, `depth == 0`, `flags == 0`, restoreable `advance`, invariant
remainder) and optional final post-test snapshots, and at least 20% estimated instruction
savings including multi-view checks, span checks, broadcasts and ramp setup.

The two targets use the same 128-bit lanes and interleave counts. AArch64 uses NEON;
x86-64 uses SSE2 with unaligned `movupd`/`movdqu` and no contraction or operand swapping
for floating arithmetic (two NaNs can expose which operand came first). The assembler's
runtime SSE4.1 capability enables `pmulld` and direct `pinsrd`/`pextrd` lane transfers.
Without it, word multiply plans decline and lane transfers use SSE2 shifts/shuffles.
The x86-64 cost model counts two-address copies, synthesized unary operations and
broadcasts, folded address calculations, and target-specific check costs.

At codegen `advance = ADD(prev, delta)` is expanded in place (with AArch64 `flag_links`
disabled). Preflight checks cover GPR inputs and scheduled Q/XMM temporaries, uniforms
and ramp; shortage declines to ordinary scalar `int_arith` before mutating RA.
After computing `j = prev + delta`, local branches to `done` (immediately **before**
`advance`'s spill store, if any) verify `j != 0`, `j <u n`, `(n >> 31) == 0`, `n - j >= threshold`,
every distinct view's liveness and privacy (`v.jsta.flags == 0`, `n <=u v.jsta.length`,
`cell.state == PRIVATE_STATE`, `cell.exports == 0`, `v.jsta.byte_end <=u cell.backing.byte_len`),
and for each distinct read stream not already proved disjoint by a pre-`LOOP` `views_apart`
guard, that either `first_r == first_w` (identical byte mapping with reads preceding write) or
`|first_r - first_w| >=u ((n - j) << shift)` (disjoint byte spans; any partial overlap bypasses).
A bounded SIMD loop processes 4 elements per step while checking the scalar `th.poll` bits
before each chunk; any bypass, pending poll, or remainder `< 4` lands at `done` with the exact
scalar index `j`, handing control to the unchanged scalar terminal compare, `POLL`, and `PHI`.
No new exit stubs are created.

When `plan_map` declines a root loop trace, `opt::vector::slp::plan_slp` attempts bounded
4-lane 32-bit Superword-Level Parallelism (`slp4`) over maximal guard-free, call-free,
barrier-free regions inside `(LOOP .. POLL)`:
- Seeding collects up to 3 contiguous 4-lane 32-bit `XSTORE` bundles (`StoreOut`) sharing a
  normalized `(view, first, base)` address key with offsets `c, c+1, c+2, c+3` (recording a
  unified cross-output program-order `store_schedule` for fallback), and/or up to 2 four-lane
  `PHI`-carried word-op bundles (`ScalarOut`).
- Recursive DAG growth (`<= 48` nodes, `<= 112` scalar ALU ops per packet) matches isomorphic
  4-lane 32-bit word ops (`ADD/SUB/MUL/BAND/BOR/BXOR/BNOT/NEG`, immediate `BSHL`, `BSAR` under
  `WordDemand::is_i32`, `BSHR` under `WordDemand::is_u32`) with commutative operand alignment,
  memoized CSE reuse, contiguous 16-byte `XLOAD` (`LoadContig`), `Splat`, and `Pack` leaves,
  rejecting cross-lane cycles, external uses of internal members, guard-reachable snapshot uses,
  non-member stores or post-`min_store` loads, and statically known partial overlaps (`1..3`).
- Cost modeling requires `>= 4` instructions saved and `>= 20%` savings after charging grouped
  per-view checks, per-stream bounds checks, disjointness and span checks, and cross-domain
  `ScalarOut` latency.
- At codegen each packet lowers in place at its last member
  instruction (`anchor`) and suppresses its earlier absorbed scalar members (no IR mutation, no
  new exits; register pressure declines cleanly before mutating RA). Memory-bearing packets emit
  grouped per-view private-backing + shared `(len - 4)` + per-stream 16-byte range checks
  and runtime 16-byte store-pair disjointness / read-vs-write disjoint-or-identical span checks;
  any violation branches before any store to an inline fallback executing scalar loads, SIMD ALU,
  and exact cross-output program-order `store_schedule` scalar stores before rejoining `done`.

## 6. Helper calls (`ir::CallInfo`)

```rust
pub struct CallInfo {
    pub name: &'static str,     // dump name
    pub addr: usize,            // extern "C" entry point (filled by the engine's table)
    pub args: &'static [ArgKind],
    pub ret: IrType,            // nil, val, int (shifted), flt, i64, ptr, bool
    pub effects: Effects,
    pub result: RetAbi,         // how the C result becomes `ret` (§6.3); Exact for helpers
}
pub enum ArgKind { Thread, Val, I64, Ptr, F64, I32, F32 }
pub enum RetAbi { Exact, Bool, Narrow { bits, signed }, Wide { signed }, F32, F64 }
pub struct Effects(u16); // PURE = 0, ALLOC 0x01, RAISE 0x02, PYTHON 0x04, STORE 0x08, LOAD 0x10,
                         // STORE_DICT 0x20, LOAD_SET 0x40, STORE_ITER 0x80, STORE_LIST 0x100,
                         // STORE_TABLE 0x200, LOAD_DICT 0x400, STORE_BUFFER 0x800, PUBLISH 0x1000
```

- `LOAD_SET` (with `LOAD` alone): the helper reads only set memory (`set.*` fields, the
  set's table) and immutable memory (object types, int, float and str contents): a deferred
  store into anything but a set's field may stay pending across it (`opt::defer`, verifier).
  *Obligation:* `set_contains` (`set::contains_known`) reads nothing else.
- `STORE_DICT` (with `STORE`, without `PYTHON`): every write the helper makes stays inside
  dicts (their `dict.*` fields, index and entry buffers, a fresh table). `opt::mem` lets a load
  survive such a call unless its memory may be a dict's: a `dict.*` field, an item of a dict's
  entries or of an array of unknown owner, raw memory of unknown region. *Obligation (the
  helper's owner):* the helper runs no Python (no user `__hash__`/`__eq__`: keys it is called
  with are guarded exact ints or strs, or it fails without writing) and writes nothing else;
  a fresh table it allocates is collection, not a write.
- `STORE_ITER` (with `STORE`, without `PYTHON`): every write is to the private state of the
  iterator the helper steps, which no IR field names. A load survives unless it reads an item
  of an array of unknown owner or raw memory of unknown region. *Obligation:* `dict_iter_next`
  (`dict::next_entry_slot`) writes only the iterator's cursor, remaining count and dict word.
- `STORE_LIST` (with `STORE`, without `PYTHON`): the helper writes only list fields or item
  storage. Loads of list fields, list items, and item arrays or raw memory of unknown origin
  do not survive. Other loads, including the source and index of a fresh sequence iterator,
  can forward across the call. This lets sinking remove an iterator used only to build a list
  with `list_append`; link snapshots and escaping iterators still require real objects.
- `STORE_TABLE` (with `STORE`, without `PYTHON`): every write stays inside the private
  native payloads of JS collection tables (`Map`/`Set`/`WeakMap`/`WeakSet`), the Rust
  buffers they own and fresh objects (a key str's hash cache may fill). A load survives
  unless it reads an item of an array of unknown owner, raw memory of unknown region, or a
  constant native object's payload. *Obligation:* `js_table_read`'s store siblings
  `js_table_store`, `js_table_delete`, `js_table_append` and `js_table_remove` hash keys in
  Rust (`Key::fast`: no `__hash__`/`__eq__`, no getter) and write only the table;
  `WeakMap`/`WeakSet` stores check the key's kind without calling anything. A `Map`/`Set`
  iterator is an instance whose fields traces read and write (`ILOAD`/`ISTORE`), so
  `js_table_iter_next`, which advances one, is a general `STORE`.
- `LOAD_DICT` (with `LOAD` alone): the helper reads only dict memory and immutable memory.
  Its CSE floor (`opt::fold`) is the last memory store, `CALLG`, `LREV`, collecting op that
  may run code, or helper call that may write a dict (`Effects::may_write_dicts`: `PYTHON`, or
  `STORE` not confined to `STORE_LIST`/`STORE_ITER`/`STORE_TABLE`), so a version-guarded
  `dict_entry_at` (an iterator prototype's `next`) is invariant across `Map` updates.
  *Obligation:* `dict_entry_at` reads one entry of the guarded dict.
- A helper with `STORE_ITER` or `STORE_TABLE` and no `PYTHON` changes no dict's keys, class or
  function, so the recorder does not re-check its version dependencies at the loop header after
  it (`Effects::keeps_versions`, `Recorder::recheck_dependencies`).

- Calls follow the platform C ABI (AAPCS64; SysV x86-64): integer-class arguments in
  x0–x7 / rdi rsi rdx rcx r8 r9 in order, `F64` and `F32` in d0–d7 / xmm0–7 (an `F32`
  argument is a `flt` ref the backend rounds to single precision there), results in x0/rax
  (d0/xmm0 for `flt`). `Thread` is the pinned TH. On x86-64, a helper's seventh and eighth
  integer-class arguments (including `Thread` in the count) go in `[rsp]` and `[rsp+8]`.
  Those slots are reserved against spills and cleared after the call. Typed native entries
  still require register-only signatures (§6.3). All slow paths are already this shape (D3).
- Op by effects: none → `CALLN`; only `LOAD` → `CALLL`; `ALLOC` (no `STORE`/`PYTHON`) →
  `CALLA`; `STORE` or `PYTHON` → `CALLS`. `RAISE` → the next instruction is `ERRCHK` on the
  result (ret `val`). `ALLOC`/`RAISE`/`PYTHON`/`PUBLISH` calls publish `th.pc` (the instruction's
  pc in the loop frame, or the enclosing call's pc inside inlined frames) and `th.base` (loop
  BASE) first. `PUBLISH` alone does not imply `ERRCHK`: the JS job tails (`jit.md` §15.1)
  return an `i64` continuation or zero to decline, not a `Value` or an exception.
  `PYTHON` helpers are not called from numeric-loop traces except the stepping helper through
  `CALLG`. Caller-saved registers are clobbered by every call.
- IR call ids (`CallId(u16)`, op2 of `CALL*`) index the engine's call table: the static
  helpers, then the typed native entries (§6.3); the reference interpreter executes calls
  through its `Env::call`, which returns the IR result (`ret` after `result`).

### 6.1 The call table (`jit::helpers`)

`helpers::table()` is the call table (pass it to `verify`; the backend reads addresses from
it); `helpers::info(id)` one row; `helpers::call(rec, id, &[args])` emits the snapshot (for
publishing helpers), the `CARG` chain, the `CALL*` and, for raising helpers, `ERRCHK`. `OBAR`, `ABAR` and `CALLG`
carry no id: they select the owner barrier, the list/dict entry barrier, or `STEP`. `Val` arguments get the boxed
`Value` bits of a typed ref (the backend boxes); `F64` the raw double.

| id | name | C signature (after `th` when listed) | ret | effects | contract |
|---|---|---|---|---|---|
| 0 `STEP` | `step` | `(th, pc: *const Ins, base: *mut Value)` = `vm::jit_api::x2_jit_step` | val | all | `CALLG` only |
| 1 `BARRIER` | `barrier` | `(th, owner: *mut GcHeader)` | nil | pure | `OBAR` slow path when `WATCH` is set |
| 2 `FLT_FLOORDIV` | `flt_floordiv` | `(th, a: f64, b: f64)` | flt | pure | `b != 0.0` guarded first |
| 3 `FLT_MOD` | `flt_mod` | `(th, a: f64, b: f64)` | flt | pure | `b != 0.0` guarded first |
| 4 `FLT_POW` | `flt_pow` | `(th, a: f64, b: f64)` | val | ALLOC RAISE | result `UNBOX`ed to flt with a guard (complex exits) |
| 5 `SIN`, 6 `COS` | `sin`, `cos` | the C library's `(x: f64)` | flt | pure | `abs(x) < inf` guarded first |
| 7 `DICT_GET` | `dict_get` | `(th, dict, key)` | val | LOAD | value or `MISSING` (absent, or the key needs Python); a subclass must retain the dict slot behind a type-version guard |
| JS shapes `JS_DICT_SET` | `js_dict_set` | `(th, dict, key, value)` | val | ALLOC RAISE STORE STORE_DICT | guarded JS own assignment; may take a compact transition by string spelling. `MISSING` before a watcher, lazy value or guest comparison |
| 8 `DICT_SET` | `dict_set` | `(th, dict, key, value)` | val | ALLOC RAISE STORE STORE_DICT | `None`, `MISSING` (needs Python, a watched dict; nothing stored) or `ERR` |
| 9 `RANGE_NEW` | `range_new` | `(th, start, stop, step)` | val | ALLOC | three ints (guarded); `MISSING` with nothing pending on failure, guarded `NE MISSING` on the snapshot before the instruction (its exit re-executes it and the interpreter raises), so it is allowed in generator bodies |
| 10 `NUM_BINARY` | `num_binary` | `(th, a, b, op: u32 = BinOp as u8)` | val | ALLOC RAISE | exact numbers (guarded): never Python |
| 11 `ALLOC_TUPLE` | `alloc_tuple` | `(th, n: i64)` | val | ALLOC | unsunk `NEWTUPLE`: `n` items `None`, filled by the trace; `MISSING` (exception cleared) on failure |
| 12 `LIST_APPEND` | `list_append` | `(th, list, item)` | val | ALLOC RAISE STORE STORE_LIST | exact list (guarded) |
| 13–17 | `getattr` `setattr` `getitem` `setitem` `iter_next` | generic protocols | val | all | object and call support (`PYTHON`); `iter_next`: `MISSING` = exhausted |
| 18 `CALL` | `call` | `(th, callee, args: *const Value, nargs: i64, kwnames)` | val | all | object and call support |
| 19 `SET_ADD` | `set_add` | `(th, set, item)` | val | ALLOC RAISE STORE | one probe (`objects::set::add_fast`): `None`, `MISSING` (needs Python, nothing added) or `ERR` (a table growth's `MemoryError`) |
| 20 `DICT_DEL` | `dict_del` | `(th, dict, key)` | val | RAISE STORE STORE_DICT | `None`; `MISSING` when absent, needs Python or the dict is watched (nothing deleted) |
| 21 `CONTAINS` | `contains` | `(th, item, container)` | val | LOAD | `True`/`False` decided without Python (dict, set, frozenset, list/tuple of scalars), else `MISSING`; guarded to the recorded outcome |
| 22 `STR_CONCAT` | `str_concat` | `(th, a, b)` | val | ALLOC RAISE | two exact strs (guarded) |
| 23 `FORMAT` | `format` | `(th, value, spec, conversion: i32)` | val | ALLOC RAISE | int/big int/float/exact str/bool/`None` (guarded); spec exact str or `UNBOUND` |
| 24 `ITER_NEXT_LEAF` | `iter_next_leaf` | `(th, iterator)` | val | ALLOC RAISE STORE | exact `enumerate`/`zip` over builtin sequence/range/dict/set iterators (checked inside): the row, `MISSING` (exhausted or another source) or `ERR` |
| 25 `ALLOC_LIST` | `alloc_list` | `(th, n: i64)` | val | ALLOC | unsunk `NEWLIST`: exact list of length `n`, items `None`; `MISSING` (exception cleared) on failure |
| 27 `CALL_PYTHON` | `call_python` | `(th, callable, nargs: i64, a0, a1, a2)` | val | all | opaque call of any callable with up to 3 positionals (`objects::call::call`, a nested activation for Python); `ERR` → `ERRCHK` exit resumes the unwinder at the call |
| 28 `CALL_PYTHON_ARGS` | `call_python_args` | `(th, callable, args: tuple, kwnames)` | val | all | opaque call with a tuple of all values (a guarded `NEWTUPLE`, sinkable) and the site's keyword names |
| 29 `STR_ITEM` | `str_item` | `(th, text, index)` | val | pure | `text[index]` as a shared one-character str, else `MISSING` (guarded `NE`) |
| 30 `ORD` | `ord` | `(text)` | val | pure | `ord` of a one-character exact str, else `MISSING` |
| 31 `SET_CONTAINS` | `set_contains` | `(th, set, key)` | val | LOAD | `key in set` for a set or frozenset whose exact type the recorder guarded (`objects::set::contains_known`; an immediate int key probes without the str hashing path): `True`/`False`, `MISSING` when a candidate with an equal hash needs Python; guarded to the recorded outcome. (`len(str)` is `FLOAD str.length`.) |
| 32 `STR_JOIN` | `str_join` | `(th, separator, items)` | val | ALLOC RAISE | `str.join` of a tuple or list of at most 8 exact strs, else `MISSING` |
| 33 `STR_MOD` | `str_mod` | `(th, template, args)` | val | ALLOC RAISE | `str % args` when every argument formats natively (`helpers::percent_leaf`), else `MISSING` |
| 35 `DICT_LOOKUP` | `dict_lookup` | `(th, dict, key)` | val | LOAD | in the table of a dict or dict subclass instance: the value, `MISSING` (absent) or `UNBOUND` (needs Python) |
| 36 `FEED` | `feed` | `(th, g, item)` | val | ALLOC STORE | `vm::generator::feed_traced`: `True` when the feeding sink took `item`, else `False`; never raises (jit.md §11 "Native consumers") |
| 37 `NEW_BUILTIN` | `new_builtin` | `(th, type, nargs i64, a0, a1)` | val | ALLOC RAISE | `enumerate`/`zip`/`reversed`/`list`/`tuple` of 1–2 exact list/tuple/str/dict arguments, or `str`/`int`/`float` of one exact int/float/str (kind-guarded; runs no Python); through the class's `typeops::direct_construct` entry (the interpreter's `CALL_BUILTIN_TYPE` step) when it has one, else the generic call |
| 38 `STR_EQ` | `str_eq` | `(a, b)` | val | pure | `True`/`False` for two exact strs (identity first) |
| 39 `STR_NEXT` | `str_next` | `(th, it)` | val | LOAD STORE | `seqiter::str_next`: the one-character str, `MISSING` (exhausted, sticky) or `UNBOUND` (a wider code point; nothing advanced) |
| 40 `NEW_ITER` | `new_iter` | `(th, x)` | val | ALLOC | `iter(x)` of an exact list/tuple/str/dict, dict view or range (`GET_ITER`); `MISSING` with nothing pending on failure. The recorder guards `NE MISSING` (no `ERRCHK`), and the exit re-executes `GET_ITER`, so it is allowed in generator bodies |
| 41 `CONTAINER_NEXT` | `container_next` | `(th, it)` | val | ALLOC RAISE STORE | `next()` of a set iterator (dict iterators use row 86): the item, `MISSING` (exhausted, sticky) or `ERR` (changed size) |
| 42 `NEW_DICT` | `new_dict` | `(th)` | val | ALLOC RAISE | `{}` (`BUILD_DICT` with no pairs) |
| 43 `SLICE_GET` | `slice_get` | `(th, seq, start, stop, step)` | val | ALLOC RAISE | `seq[start:stop:step]` of an exact list/tuple/str/bytes with int/`None` parts (the fused `BUILD_SLICE` + `GET_ITEM`); `UNBOUND` otherwise, nothing done |
| 44 `LIST_SET_SLICE` | `list_set_slice` | `(th, list, start, stop, step, value)` | val | ALLOC RAISE STORE | `list[start:stop:step] = value` from an exact list/tuple (the fused `BUILD_SLICE` + `SET_ITEM`); `None`, `ERR` or `UNBOUND` |
| 45 `NEW_SLICE` | `new_slice` | `(th, start, stop, step)` | val | ALLOC RAISE | a slice object (`BUILD_SLICE` that does not fuse) |
| 46 `ITEM_SLICE` | `item_slice` | `(th, seq, slice)` | val | ALLOC RAISE | `seq[slice]` as `slice_get` on the slice's parts |
| 47 `NATIVE_METHOD` | `native_method` | `(th, callee, nargs i64, receiver, a0, a1)` | val | ALLOC RAISE LOAD STORE | a whitelisted method of an exact str/list/dict (`calls::NATIVE_METHODS`: `str.join`/`split`/`strip`/…, `list.extend`/`pop`/`insert`/…, `dict.items`/`keys`/`values`/…) with kind-guarded arguments that keep it free of Python |
| 48 `MAKE_FUNCTION` | `make_function` | `(th, code, spec i64, parent, w0, w1)` | val | ALLOC RAISE | `MAKE_FUNCTION` with its ≤ 2 window values (defaults, closure cells…) by value, in the parent function's globals/builtins |
| 139 `ALLOC_CELL` | `alloc_cell` | `(th)` | val | ALLOC | Unsunk `NEWCELL` refill: empty closure cell, or `MISSING` on allocation failure for interpreter replay. |
| 140 `CAPTURE_FUNCTION` | `capture_function` | `(th, code, parent, cells)` | val | ALLOC | closure-only construction from an existing tuple of captured cells; `MISSING` on allocation failure |
| 49 `GLOBAL_LOOKUP` | `global_lookup` | `(globals, builtins, name)` | val | LOAD | an uncached `LOAD_GLOBAL`: the value in the exact globals dict, else builtins; `UNBOUND` when missing, lazy or not a dict (the interpreter decides) |
| 50 `SET_REMOVE` | `set_remove` | `(th, set, key, missing_ok i64)` | val | STORE | `set.remove`/`set.discard` with one probe (`objects::set::remove_fast`) when it runs no Python; `UNBOUND` (nothing changed) when it would, or `remove`'s key is absent; never allocates or raises |
| 51 `SLICE_REV` | `slice_rev` | `(th, seq, start, stop)` | val | ALLOC RAISE | `seq[start:stop][::-1]` at once (a dying slice copy fused with its reversal, `Recorder::fuse_previous`); `UNBOUND` for other kinds |
| 52 `LIST_REVERSE_RANGE` | `list_reverse_range` | `(th, list, start, stop)` | val | LOAD STORE | the large-list path of `l[a:b] = l[a:b][::-1]`: the normalised range reversed in place with an indexed barrier; `None` or `UNBOUND` |
| 53 `SLICE_REV_BY` | `slice_rev_by` | `(th, seq, slice)` | val | ALLOC RAISE | `seq[slice][::-1]` at once for a step-less slice object (an unfused copy `FreshKind::SliceBy` fused with its reversal); `UNBOUND` otherwise |
| 54 `NUM_ARITH` | `num_arith` | `(th, a, b, op i32)` | val | ALLOC RAISE | `a op b` (`objects::BinOp` index) of exact numbers where an operand or the result is a big int (`access::int_binary` for operators without a `bigint::INT_*` helper); the boxed result, `ERR`, or `UNBOUND` when an operand is not an exact number |
| 55 `NUM_COMPARE` | `num_compare` | `(a, b, op i32)` | val | pure | `a op b` (`helpers::RICH_OPS` index) of exact numbers, big ints included: `True`/`False`, `UNBOUND` for other operands. After a guarded `int_mod` or `int_mulmod` remainder by a constant exact int, the recorder folds `r < 0` for a positive divisor or `r > 0` for a negative one to `False`, including reversed comparisons. This does not assume a float remainder is ordered. |
| 56 `BOX_WIDE` | `box_wide` | `(th, x i64)` | val | ALLOC | a wide int (§2.1) as a `Value`: the immediate, or a new big int; `MISSING` when that allocation fails (`access::box_wide` guards it) |
| 57 `EXC_SWAP` | `exc_swap` | `(th, value)` | val | LOAD STORE | `EXC_ENTER`: the previous handled exception, `value` installed (`top_handled`/`set_top_handled`) |
| 58 `EXC_SET` | `exc_set` | `(th, value)` | val | STORE | `EXC_LEAVE`: `set_top_handled(value)`; `None` |
| 59 `RAISE_CAUGHT` | `raise_caught` | `(th, exception, function, pc)` | val | ALLOC LOAD STORE | an exception raised natively in the loop frame (running `function`, at word offset `pc`, an immediate int) taken to the handler covering it (`vm::unwind::raise_caught`: implicit chaining, the frame's traceback entry with its frame object): the exception for `exc_dst`, or `UNBOUND` while tracing is active (nothing done); never raises |
| 60 `RAISED_BY` | `raised_by` | `(th, kind i64, a, b)` | val | ALLOC LOAD STORE | the exception an operation the recorder proved raising raises (0: `a[b]`, 1: `a(b)` of a native callee), materialised and taken out of the runtime (`access::raise_natively`); `UNBOUND` when it did not raise |
| `natives::JS_CONCAT2/3/4` | `js_concat2`, `js_concat3`, `js_concat4` | `(th, str, str[, str[, str]])` | val | ALLOC RAISE | Join exact, type-guarded JS strings as UTF-16. Native-stack input references stay rooted through allocation; no boxed operand window or type-decline check. A pair of adjacent lone surrogate halves joins even across empty pieces. |
| `natives::JS_APPEND_REPEAT` | `js_append_repeat` | `(th, str, str, count i64)` | val | ALLOC | Append 1–128 copies of a piece of up to 32 code points. Declines a surrogate pair across any seam, active instrumentation, or allocation failure; a guarded unbox replays the original addition. |
| `natives::JS_CONCAT_COMPARE` | `js_concat_compare` | `(str, str, str, str, str, equality i64)` | i64 | LOAD | Compare the joined first four parts to the fifth without a temporary string. Equality matches the join's canonical representation; relational operations compare UTF-16 units. |
| `natives::JS_UTF16_DECODED` | `js_utf16_decoded` | `(str)` | i64 | LOAD | Whether the string contains no adjacent surrogate halves stored as separate code points. |
| `natives::JS_CONCAT_INT/FLOAT` | `js_concat_int`, `js_concat_float` | `(th, str, value i64 \| f64, number_first i64)` | val | ALLOC RAISE | JS `+` of a type-guarded exact str and an `int`- or `flt`-typed number (`record::js` `concat_number`; `number_first` nonzero for `n + str`): `string::concat_i64` writes an int's digits straight into the joined string, `js_runtime::js_concat_number` a double's shortest spelling formatted on the stack. |
| 61 `STR_BUILD` | `str_build` | `(th, n i64, p0, p1, p2, p3)` | val | ALLOC RAISE | `p0 + … + p(n-1)` of 2–4 exact strs in one allocation: a fused `+` chain (`access::str_concat_at`) or `BUILD_STR`'s pieces, both with one identity rule (one non-empty part is that part, an empty result the shared empty str); `UNBOUND` when a part is not an exact str |
| 62 `STR_JOIN_ITEMS` | `str_join_items` | `(th, sep, n i64, i0, i1, i2)` | val | ALLOC RAISE | `sep.join(t)` of a tuple `t` the trace built (`access::tuple_items`), its 1–3 exact-str items passed directly so the tuple sinks; `UNBOUND` otherwise |
| 63 `RAISE_THROUGH` | `raise_through` | `(th, exception, shape, locals)` | val | ALLOC LOAD STORE | a `raise` in inlined frames into the loop frame's handler (`vm::unwind::raise_through_shared`; `shape` the constant `(f1, pc1, …, loop_pc)`, `locals` each inlined frame's `nlocals` values, preceded by its live function if `fi` is `None`): the exception for `exc_dst`, `UNBOUND` otherwise; never raises |
| 64 `NEW_DIRECT` | `new_direct` | `(th, cls, nargs i64, a0, a1)` | val | ALLOC RAISE | `cls(a0, …)` through `objects::typeops::direct_construct` (exception classes: the instance and its `args` tuple, no `__init__` call); `UNBOUND` when the class has none |
| 65 `GETSET_GET` | `getset_get` | `(th, descriptor, obj)` | val | ALLOC RAISE LOAD | `obj.name` through a builtin `getset_descriptor` (`exc.args`), the receiver's type version guarded (`access::native_getter`) |
| 66 `DICT_MERGE_STR` | `dict_merge_str` | `(th, target, source)` | val | ALLOC RAISE STORE LOAD | `DICT_MERGE` of an exact dict of exact-str keys none of which is in the exact dict `target` yet: `None`, `MISSING` (nothing merged; the interpreter raises the repeated keyword) or `ERR` (`access::dict_merge`) |
| 67 `LIST_EXTEND` | `list_extend` | `(th, target, source)` | val | ALLOC RAISE STORE LOAD | `LIST_EXTEND` of an exact list by an exact list or tuple: `None`, `MISSING` (another source, nothing changed) or `ERR` (`access::list_extend`) |
| 68 `FORMAT_SPEC` | `format_spec` | `(th, value, word i64)` | val | ALLOC RAISE | `FORMAT_VALUE` of an int, float or exact str (kind guarded) by a constant spec and conversion the recorder parsed into one word (`objects::format::compact_spec`, `access::format_value`); single-pass `format_compact`; the str or `ERR` |
| 69 `STR_PLAN` | `str_plan` | `(th, plan, p0, p1, p2, p3)` | val | ALLOC RAISE | `BUILD_STR` by a plan (`access::build_planned`, `objects::format::build_plan`): `plan` an exact tuple (≤ 16 items) of constant strs, `None` for the next part (an exact str) and int pairs (a compact word's high and low 32 bits) for the next part formatted in place: the `format_spec` calls of a pure run (`Recorder::begin_run`: every snapshot until the `BUILD_STR` is the run's first, so exits re-run the f-string) are dropped and their fields laid out in the one allocation; `BUILD_STR`'s identity rule; `UNBOUND` when malformed |
| 70 `FEED_FLOAT_SUM` | `feed_float_sum` | `(g)` | ptr | pure | `vm::generator::feed_float_sum`: the address of the feeding sink's `objects::FloatSum` (`sum()` with a float total), 0 when there is none; fixed for the `consume` run, so CSE puts it in the pre-roll (`iter::feed_yield`) |
| 71 `GEN_NEW` | `gen_new` | `(th, func, nargs: i64)` | val | ALLOC | a fresh `Created` generator or coroutine of an exact resumable function: image slot 0 is itself, `image_top` covering parameters `pb..pb+nargs` (the last set to `None`, the ones below dead, one barrier for all); the trace then `ASTORE`s the arguments into the image (`AREF (FREF g gen.image) KI64 i`) and `OBAR g`; `MISSING` with nothing pending on failure, guarded `NE MISSING` (the exit re-executes the call) |
| 72 `GEN_PUSH` | `gen_push` | `(th, caller: ptr, g, ret: ptr, packed: i64)` | ptr | STORE | pushes `g`, which the trace suspended synthetically, as a generator frame above the caller frame, as `resume_in_driver` does when `SEND`/`ITER_NEXT` resumes it: copies the image, writes the header (`caller`, `ret` = (`ret`, Gen), `func`, info(`ret_dst`, flags, 0)), state `Running`, pushes the handled entry, `th.depth += 1`, `th.base` = the new base. `packed` = `ret_dst \| flags << 16 \| room << 32` (`room`: the slots the target trace needs from the new base). Returns the new base, or 0 with nothing done when there is no room or the recursion limit is reached; the recorder guards `NE 0` (the exit re-executes the instruction) |
| 73 `GEN_RETIRE` | `gen_retire` | `(th, g)` | nil | STORE | `finish_object` of the running generator `g`: state `Finished`, image dropped, its handled entry popped |
| 74 `UNBOX_WIDE` | `unbox_wide` | `(x)` | i64 | pure | the wide int (§2.1) of an exact int `x`: an immediate's value, or an inline `BigInt` that fits 64 bits; `i64::MIN` otherwise (also for -2**63, which then takes the boxed path), guarded `NE r KI64 MIN` on the snapshot before the instruction that reads the slot (`access::load_wide`) |
| 75 `LIST_CONCAT` | `list_concat` | `(th, a, b)` | val | ALLOC RAISE | `a + b` of two exact lists (kinds guarded): the new list, or `ERR` (`ERRCHK`) |
| 76 `FEED_INT_SUM` | `feed_int_sum` | `(g)` | ptr | pure | stable address of the generator's consuming `IntSum`, or zero for another consumer; the trace checks `active` before adding a signed-64-bit item |
| 77 `STR_SPLIT_COUNT` | `str_split_count` | `(text, upper: i64)` | i64 | pure | number of whitespace-separated fields in an exact string, without constructing a list; negative for other types or if `upper` was requested for non-ASCII text |
| 78 `STR_PLAN_LEN` | `str_plan_len` | `(th, plan, p0, p1, p2, p3)` | i64 | LOAD | Code-point length of a supported format plan without rendering. Negative if a field, digit limit, or allocation observer needs ordinary formatting. |
| 79 `LIST_ITEMS_MATCH` | `list_items_match` | `(list, expected_tuple)` | i64 | LOAD | Match the complete sequence of element identities against the trace-rooted tuple, without Python equality. |
| 80 `STR_COPY` | `str_copy` | `(th, template)` | val | ALLOC | Fresh exact string for an unsunk `NEWSTR`; `MISSING` on allocation failure. |
| 81 `ALLOC_COMPACT_DICT` | `alloc_compact_dict` | `(th, template)` | val | ALLOC | Allocate a compact exact dict from its immutable template, with values initialized to `None`; `MISSING` on failure. |
| 83 `SEQ_FOLD` | `seq_fold` | `(xs, op: i64)` | val | LOAD | `min` (op 0), `max` (1) or `sum` (2) of an exact list or tuple, without Python: all items immediate ints (or, for `min`/`max`, all floats; `item < best` / `item > best`, the first wins ties), an int sum within the immediate range; else `MISSING`, guarded `NE MISSING` by the recorder |
| 84 `LIST_BARRIER` | `list_barrier` | `(th, list, index: i64)` | nil | STORE | remember the appended or overwritten list slot |
| 85 `DICT_BARRIER` | `dict_barrier` | `(th, dict, index: i64)` | nil | STORE | remember an overwritten ordered entry |
| 86 `DICT_ITER_NEXT` | `dict_iter_next` | `(it, end_only: i64)` | ptr | STORE STORE_ITER | one step of an exact forward dict key/value/item iterator (`objects::dict::next_entry_slot`): the address of the entry's key word (the value word follows), loaded by `ALOAD`s right after the call; 0 when exhausted (the dict released, sticky), 1 when the step raises (nothing moved). Guarded `UGT 1` for an entry; a recorded exhaustion passes `end_only` 1 (the step is taken only when it finds the end, else 1 and nothing moved) and guards `EQ 0`: every rejected outcome leaves the iterator as it was. The item row is a `NEWTUPLE` emitted before the call (sunk unless it escapes) |
| 94 `RANGE_ITER` | `range_iter` | `(th, start, stop, step)` | val | ALLOC | `iter(range(start, stop, step))` of immediate ints without the range (`objects::range::iter_small`): the loop frame's `CALL` of `range` and the `GET_ITER` of its result right after (the range dead after it) fuse, also in an inlined callee or generator body when the `GET_ITER` is the call's next instruction (`Recorder::inner_group`) (`FreshKind::Range`, `Recorder::fuse_previous`): the call's IR is rolled back and this helper made instead, `MISSING` (zero step, other parts, `MemoryError`; nothing pending) guarded `NE MISSING` on the call's snapshot. With one or two `int` arguments (step 1) the fused pair is no call: `SUBOV stop start`, `MAX … 0` and `NEWITER type #2` with its two stores (ADR 0161) |
| 95 `CONSUMER_BUILD` | `consumer_build` | `(th, op: i64, items)` | val | ALLOC | `sorted` (op 0), `set` (1), `frozenset` (2) or `dict` (3) of the tuple an inlined consumer collected (`record/consume.rs`), when that runs no Python: numbers or exact strs to sort, numbers, exact strs or `None` to hash, exact pairs with such keys for `dict`; `MISSING` otherwise or on `MemoryError` (nothing pending), guarded `NE MISSING` under the mark's snapshot |
| 89 `POW` | `pow` | the C library's `(x: f64, y: f64)` | flt | pure | `x ** y` with a constant finite nonzero exponent that is not a half-integer (`record::arith::flt_pow`): `x > 0.0` guarded first and the result `< inf` after (an overflow exits; the interpreter raises `OverflowError`); there it is exactly `float.__pow__` |
| 34 `GEN_NEXT` | `gen_next` | `(th, iterator)` | val | all | `next()` of a generator (or any iterator): item, `MISSING` (exhausted) or `ERR`; the outcome guard follows on a snapshot taken after the call (`Recorder::snap_after`), never the pre-call one |
| 26 `ALLOC_OBJECT` | `alloc_object` | `(th, class: *mut GcHeader, slots: i64)` | val | ALLOC | unsunk `NEWOBJ`: `instance::new(class)` with its first `slots` inline values bound to `None` (as an exit's unsink binds them); `MISSING` (exception cleared) on failure or when `slots` exceeds the class's inline capacity |
| 107 `CONTEXT_ENTER` | `context_enter` | `(th, callee)` | val | STORE | `Context.run`'s entry for a `CONT_CONTEXT` frame (ADR 0121, `calls::context_run`): when `callee` is `Context.run` bound to a context that is not entered, enters it and returns the context current before (any value, `UNBOUND` included); else `MISSING` with nothing done, guarded `NE MISSING` after every other guard of the `CALL_EX` |
| 108 `CONTEXT_EXIT` | `context_exit` | `(th, previous)` | nil | STORE | the `CONT_CONTEXT` frame's `RETURN` (`Recorder::return_frame`): back to `previous`, the frame's saved word |
| 109 `TASK_STEP_PROBE` | `task_step_probe` | `(th, callee, positional, keywords)` | val | LOAD | the coroutine of the asyncio task step a `CALL_EX` of `Context.run(step)` makes (ADR 0121, `vm::generator::TaskStepHooks::probe`), `MISSING` otherwise; no effect |
| 110 `TASK_STEP_ENTER` | `task_step_enter` | `(th, callee, positional, keywords)` | val | ALLOC RAISE STORE LOAD | the step's entry (probe, then `enter`): the context current before it, `MISSING` with nothing done when the probe declines; guarded `NE MISSING` after every guard of the step (`calls::task_step`) |
| 111 `TASK_STEP_FINISH` | `task_step_finish` | `(th, previous, value, kind: i64)` | val | all | the step's end at its coroutine body's `YIELD` (kind 0) or `RETURN` (1) (`TaskStepHooks::finish`: the task's bookkeeping, may call `loop.call_soon`, then `leave_task` and the context's exit): `None`, or an error raised at the `CALL_EX` |
| 113 `HALF_POW` | `half_pow` | `(x: f64, y: f64)`: `float::positive_power` | flt | pure | `x ** y` with a constant half-integer exponent (`halfpow::twice`) on a base guarded inside `halfpow::base_range`: the correctly rounded power (ADR 0160), finite there. With `|2y| <= 7` on a host with a fused multiply it is not a call: `record::arith::inline_half_power` emits `halfpow::candidates` (the fast path's own operations through `halfpow::Ops`: `FPMATH sqrt`, `ADD`, `SUB`, `MUL`, `DIV`, `MULERR`) and guards `EQ more less`, the rounding test `half_power` makes before its exact fallback; it does so only when the test passes for the base the recording met, so the guard's exit (the interpreter computes the exact power) is taken for about one base in 2^39 |
| 128 `EXC_PENDING` | `exc_pending` | `(th)` | val | LOAD RAISE | `ERR` when `th.exc` is not `None`, else `None`; follows a typed call with `CALLBACKS` (§6.3) so the `ERRCHK` after it raises an exception a callback left pending out of the call |
| 129 `JS_BIGINT_BINARY` | `js_bigint_binary` | `(th, a, b, op: i32)` | val | ALLOC RAISE | The integer kernel `BinOp::ALL[op]` (`js_runtime::js_bigint_binop` of the `JS_OP_*`) on two type-guarded JS BigInts: no operand checks, only the operator's `RangeError`s. |
| `bigint::{ADD,SUB,MUL,MOD}` | `js_bigint_add`, `js_bigint_sub`, `js_bigint_mul`, `js_bigint_mod` | `(th, a, b)` | val | ALLOC RAISE | Exact operation selected when recording two class-guarded JS BigInts; operands may change width or sign. |
| `bigint::SQUARE` | `js_bigint_square` | `(th, a)` | val | ALLOC RAISE | A class-guarded BigInt raised to the proven constant `2n`, including the JS power size limit for external digits. |
| `bigint::NORMALIZED_PRODUCT` | `js_bigint_normalized_product` | `(th, a, b, m)` | val | ALLOC | `(a*b)%m`, then `r < 0 ? m+r : r`. Positive inline moduli use the stack-product kernel. `MISSING` replays at the original product. |
| `bigint::INT_{ADD,SUB,MUL,FLOORDIV,MOD,LSHIFT,RSHIFT,AND,XOR,OR}` | `int_add`, `int_sub`, … | `(th, a, b)` | val | ALLOC RAISE | `NUM_ARITH` with its operator fixed (`access::int_binary`/`int_unary`): two ints go straight to the integer kernel, any other operands through `num_arith`. |
| `bigint::INT_ORN` | `int_orn` | `(th, a, b)` | val | ALLOC | Fused Python `a | ~b` when `~b` has no other consumer (`opt::bigint::fuse`): avoids allocating `~b`. `UNBOUND` (nothing pending) replays at `~b` for non-exact operands, allocation observers, or allocation errors. |
| `bigint::INT_ANDN` | `int_andn` | `(th, a, b)` | val | ALLOC | Fused Python `a & ~b` when `~b` has no other consumer (`opt::bigint::fuse`): avoids allocating `~b`. `UNBOUND` (nothing pending) replays at `~b`. |
| `bigint::INT_LSHIFT_OR` | `int_lshift_or` | `(th, x, k, y)` | val | ALLOC | Fused Python `(x << k) | y` when `x << k` has no other consumer (`opt::bigint::fuse`): shifts and merges `y` in one allocation when both are non-negative inline magnitudes or `0 <= y < 2^k`. `UNBOUND` (nothing pending) replays at `x << k`. |
| `bigint::INT_*_FRESH` | `int_add_fresh`, `int_and_fresh`, … | `(th, a, b)` / `(th, x, k, y)` | val | ALLOC / ALLOC RAISE | Exact-int specialization of `INT_*` / `INT_ORN` / `INT_ANDN` / `INT_LSHIFT_OR` that never returns an input pointer as a `>= 3`-limb inline magnitude (`opt::bigint` chain heads); returns `UNBOUND` (nothing pending) for non-exact-int operands (`bool`, `float`, `int` subclasses, custom objects) so the trace exits and replays the original bytecode. |
| `bigint::INT_*_INPLACE` | `int_add_inplace`, `int_and_inplace`, … | `(th, dst, b)` / `(th, dst, k, y)` | val | ALLOC / ALLOC RAISE | Reuses `dst`'s allocated slot in place when both operands are exact ints, `dst` is a dead exclusively owned inline magnitude, and the result fits its size class (`opt::bigint`); returns `UNBOUND` (nothing pending) without mutating `dst` for non-exact-int operands (preserving operand order on replay), and falls back to fresh allocation without mutating `dst` otherwise. |
| `bigint::INT_FUSED{1..6}` | `int_fused1` … `int_fused6` | `(th, v0 … vn-1, site: ptr)` | ptr | ALLOC | One fused big-int region (§2.1 "Fused big-int regions") on its `n` operands: the address of its outputs (`Value`s the trace reads with volatile `XLOAD`s), or null (nothing pending) to replay the region from its first operation. `site` is the trace-owned `FusedSite`; bit 0 set marks the loop body's copy, which may write outputs into the storage of values earlier iterations handed back (`donate`, `donate2`). |
| `bigint::INT_MULMOD` | `int_mulmod` | `(th, a, b, m)` | val | ALLOC | Python's `(a*b)%m` for a product whose only use is the remainder (`arith::product_candidate`): four-limb operands by `2^256 - c` without allocating the product (unless allocations are observed), other ints through both operators. `MISSING` (an operand that is not an exact int or bool, `ZeroDivisionError`, `MemoryError`) replays at the product. |
| `bigint::ADD_IF_NEGATIVE` | `js_bigint_add_if_negative` | `(th, r, b)` | val | ALLOC | Return `r` unchanged unless it is negative, then add `b+r`. Both inputs are class-guarded BigInts; MISSING replays at the conditional on allocation failure. |
| 142 `JS_BIGINT_MULMOD` | `js_bigint_mulmod` | `(th, a, b, m)` | val | ALLOC | Truncating `(a*b)%m` for three guarded BigInts without allocating a product; `MISSING` retries at the producer. |
| 130 `ALLOC_BIGINT` | `alloc_bigint` | `(th, class: ptr)` | val | ALLOC | Unsunk `NEWBIGINT` slow path: a fresh inline zero (never a shared small BigInt: the trace writes its payload), or `MISSING` (exception cleared). |
| 131 `JS_BIGINT_UNARY` | `js_bigint_unary` | `(th, a, op: i32)` | val | ALLOC RAISE | Negation, inversion or update of a guarded JS BigInt. |
| 132 `JS_BIGINT_COMPARE` | `js_bigint_compare` | `(a, b, op: i32)` | val | pure | Exact comparison of a JS BigInt with a BigInt, Number or boolean. |
| 133 `STR_COMPARE` | `str_compare` | `(a, b)` | i64 | pure | Python's `str` order (`string::compare`, code points) of two guarded exact strs as -1, 0 or 1, guarded against 0 by the ordering |
| 134 `JS_STR_COMPARE` | `js_str_compare` | `(th, a, b, op: i64)` | val | pure | JS `<`, `<=`, `>`, `>=` (`op` a `JS_OP_*`) of two guarded strings through `js_compare_lt` (UTF-16 code units, operands swapped and negated as `js_binop_slow` does): `True` or `False` |
| 135 `STR_EQ_FOLD` | `str_eq_fold` | `(th, a, b, mode: i64)` | val | ALLOC RAISE | `convert(a) == convert(b)` (mode `STR_FOLD_BOTH`) or `convert(a) == b` for `lower`, `upper` or `casefold`, Python's or (`STR_FOLD_JS`) JS's conversions: Latin-1 operands compare unit by unit without allocating (`string::latin1_case_eq`); others build the converted strs. `True`, `False`, `UNBOUND` (not exact strs) or `ERR` |
| 136 `STR_EQ_SLICE` | `str_eq_slice` | `(text, start, stop, other, mode: i64)` | val | pure | `text[start:stop] == other` without the slice (`string::slice_eq`): Python bounds (ints or `None`, `list::unit_bounds`), or JS `slice`/`substring` bounds (ints or `undefined`) of a text without astral code points; `UNBOUND` for other operands |
| 137 `STR_SPLIT_JOIN` | `str_split_join` | `(th, replace, text, old, new, units: i64)` | val | ALLOC | a fused split then join: `text.replace(old, new)` through the `str.replace` descriptor `replace`; `MISSING` (nothing pending) when an operand is not an exact str, `old` is empty, `units` is set and an operand is wider than Latin-1, or the replace fails |
| 138 `STR_UTF8_LEN` | `str_utf8_len` | `(text)` | i64 | pure | UTF-8 length of an exact str without encoding it; -1 for a surrogate (the encode would raise) or another type |
| 123 `SEQ_INDEX` | `seq_index` | `(container, item, start, stop)` | val | LOAD | First matching index for an exact list/tuple or its bound `index` method; `MISSING` on absence or if comparing items or converting bounds needs Python. No user code runs before a miss. |

**Allocation helpers and the collector.** Rows 11, 25 and 26 are the backend's lowering of an
unsunk `NEWTUPLE`/`NEWLIST`/`NEWOBJ` (guarded, with the snapshot of the allocating instruction):
a `MISSING` result exits there and the interpreter re-executes the instruction, raising
`MemoryError` itself. Every `ALLOC` call (these, `CALLA`/`CALLS` rows, the step) may collect.
The rule that keeps the trace's references alive is the collector's conservative root scan of
the native stack and registers (heap-gc.md "Roots, conservative"; gc.md model): the heap never
moves, so nothing is updated, and a reference only has to be findable. Across a call the
backend keeps every live heap reference in a callee-saved register (saved on the native stack
by the callee or captured by the collector) or a spill slot of the trace's spill area on the
native stack; caller-saved registers are clobbered by the call anyway, so a value live across
it is necessarily in one of those. Raw interior pointers (`list.items`, `AREF`) keep their
buffer alive the same way; loads of them are not reused across a call that may reallocate it.
Values the trace holds only boxed in frame slots stay reachable through the precise value-stack
scan.

**Access, iteration and call lowerings** (`record/{access,iter,calls}.rs`; every one first checks at record time
that the interpreter is about to take the same hit, else `CALLG`): `LOAD_GLOBAL_CACHED` loads
the frame function (`XLOAD [BASE-16]`), guards `func.globals`/`func.builtins` identity and
their `dict.keys_version` (or depends on the dicts, jit.md §16), then loads the value through
the holder's storage (§3.5: `dict.entries`, `dict.table`, or a compact dict's values), never
through the cached slot address, which a detached table's rebuild leaves dangling;
`LOAD_ATTR_DICT` /
`STORE_ATTR_DICT` (overwrite of a bound value) guard `type.version` and `used > index`
(`hdr.aux & 0xff00`), then `ILOAD`/`ISTORE` + `NE UNBOUND` (+ `OBAR`); `LOAD_ATTR_CLASS`,
`LOAD_METHOD_FUNC` (no shadow check) are `KOBJ cached` behind the type version (a class
receiver adds its own `type.version`); `_MODULE` forms guard the module's identity and its
namespace's keys version; `_POLY` uses the entry whose version is the receiver's; list/tuple
items, `UNPACK`, cells, range and sequence iteration as in §3.5; dict items through
`DICT_GET`/`DICT_SET` (subclasses must retain the corresponding dict slot). A subscription
of a subclass instance whose key was absent at recording (decided without Python) guards the
type version and `dict_lookup` `MISSING` (`DPROBE` exits on an empty bucket, so absence is the
helper's; in a root loop a `SNAP_DICT_GET_MISS` snapshot, as `dict.get`), then runs
`__missing__`: a plain Python one inlined above the frame, a native one
through its trace body (`defaultdict` with a builtin class factory); other misses replay the
lookup so `__missing__` can run. Exact bytes and bytearray subscripts and
iterator steps guard the current length before loading a byte. Bytearray reads and writes
reload the current window pointer; a byte store guards the index and immediate value range
before writing. Exact `array` scalar subscriptions can use the live word layout for
`f`, `i`, `q` and eight-byte `l` (§3.5). The same integer accesses apply to writable,
one-dimensional, contiguous `memoryview` aliases within counted native storage.
Other formats or layouts use the checked native slot. Neither path reuses a span across
a call that could resize the owner or release the view.
Buffered iteration uses a checked native step only when it
can return a complete line without a raw callback. A native method may supply a non-reentrant
trace body, which either completes the call or declines before any observable effect.
A definition may also carry a probe (`objects::ProbeFn`, `MethodDef::with_probe`): whether
its trace body would take the receiver, arguments and keyword names as they are now, read
only. The recorder asks it once (`calls::trace_declines`) and keeps a call the body would
decline on `CALLG`; a body that declines later exits the trace, and the side trace recorded
there asks again. `str.join` has a body for an exact str, list or tuple (read in place; a
non-str item raises its `TypeError`) and `print` for one exact ASCII str written to
`sys.stdout` or to a `file=` argument, each with its probe (`print`'s includes the room left
in the text layer's pending buffer, so the write that must flush is recorded as `CALLG`).
`TRACE_NATIVE` handles up to three arguments, including keyword values and an unbound
method's receiver. For four positional arguments and no keywords or bound receiver,
`js_native_four` guards the callee's identity and definition and calls its static checked body with the four
values. Either entry declines before effects and replays the interpreter's original call.
Object literal spread, rest and data definition accept ordinary callback-free properties:
data-only sources, frozen or with described non-enumerable keys (skipped), copy their string
keys and then their symbols in insertion order; the interpreter's spread and rest share that
kernel. Private data declarations and field writes retain their weak table's GC barrier.
A private read finds the receiver's record in its brand's weak table in place when the
recording receiver's entry sits in its home slot or the next: the table's slot address and
shift are loaded (a store or a call that may store kills them), the key's home slot is computed
as `Entries::home` does and the matching slot selected, and any other receiver exits;
`js_private_record` serves the others. A brand's table stays at most a quarter full (other
weak tables half).
`WeakMap` `get`/`set`/`has`/`delete` and `WeakSet` `add`/`has`/`delete` on an exact receiver
run as collection leaves on its weak table: the receiver's class and its table's class are
guarded and `js_table_read`/`js_table_store`/`js_table_delete` take the table (a store of a
key that cannot be held weakly declines before any effect, to the method's `TypeError`).
The checked bodies of `WeakMap` `get`/`has` and `WeakSet` `has` serve other receivers. The
event loop's `now` and the close of an array iterator without a `return` method also have
checked bodies. Accessors, index keys, key coercions and incompatible brands keep the interpreter's
semantics.
Native-backed subclasses use type-version guards; method traces guard that no instance value
shadows the descriptor. A builtin subclass instance (of `dict`, `int`, `str`, `bytes`,
`bytearray`, `list`, `tuple`, `set`, `frozenset`, `frozendict` or an exception) has its trailing
fields where `objects::instance::fields_at` says: `round_up(base + (count << shift), 8) + extra`
bytes from the header, `count` the immutable length word its family is sized by (a list's
inline capacity, a tuple's, bytes' or str's length, an exception's detail count), under a guard
of the word that selects the formula (a dict's or int's `aux`, a str's width and storage bits).
The trace evaluates it on the receiver and reads the `__dict__` field there (unset, or an exact
dict the `DPROBE` absence probe checks for the name) and its slot fields; the baseline tier and
the interpreter's fast method leaf read the same field (`instance::KNOWN_FIELDS`,
`instance::family_field`). Other receivers look up the current instance namespace by name
(`attr_lookup`, `attr_field`). JS `Map`/`Set`/`WeakMap`/`WeakSet` subclass
instances whose class has a version take the collection leaves of the base class under an
exact guard of that class.
An uncontended native lock returns its cached bound exit and `True` to the `WITH_ENTER`
window; contention and exceptional exits use the ordinary context-manager protocol.
A manager whose type's `__enter__` (arity 1) and `__exit__` are plain Python methods enters
as the interpreter does (`vm::dunder::start_with_enter`): its type version guarded, the bound
exit a `NEWMETHOD` (sinkable), then `__enter__` inlined in a `CONT_WITH_ENTER` frame keeping
the exit in its saved word, whose `RETURN` writes the exit and the result to the window. On
the normal edge a bound Python exit `vm::dunder::exit_params` accepts is inlined as the
interpreter's `PY` frame, with `(self, None, None, None)` (a packing exit's `*args` a
sinkable `NEWTUPLE`); the exceptional edge stays `CALLG`. A `with` whose method cannot be
inlined ends the trace before the instruction, as a call does (jit.md §15).
The call whitelist (`len`, `abs`, `min`/`max` of two ints or two
floats, `isinstance` true by the MRO for a class whose metaclass is `type`, `math.sqrt/sin/
cos/floor`, `range(...)`, `list.append`) behind a callee identity guard. A Python callee aborts
the recording only when the binder must handle the call (keyword-only or variadic parameters,
too many values, keywords); an exact function called positionally is inlined: callee identity
guard, trailing defaults as constants under a `func.version` guard, then
`Recorder::push_frame` (frames, snapshots and returns are the recorder core's). A generator
function's call runs through `CALLG`. Container bytecodes: `LIST_APPEND` (helper),
`SET_ADD` (inline or helper, §3.6), `DICT_SET`/`DEL_ITEM` (helpers + `NE MISSING`),
`CMP_IN`/`CMP_NOT_IN` and `BR_CMP` membership (an exact set or frozenset: its type guarded,
inline probe or `set_contains`; an exact dict, or a dict subclass such as `OrderedDict` whose
`__contains__` is dict's under a type-version guard, with an int, str or inline heap int key:
the `DPROBE` of a subscript; else `contains`; guarded to the outcome), `SET_ITEM` of a present
int or str key on a dict subclass whose native `__setitem__` overwrites as dict's does
(`MethodDef::dict_overwrite`, `OrderedDict`; type version guarded): the entry stored in place,
`next(it)` of one exact forward dict key or value iterator with an entry ahead (the
iterator's type guarded, `dict_iter_next` guarded to an entry: exhaustion and a size change
exit to the call, which raises), `FORMAT_VALUE` (an exact str as itself, else `format`),
`BUILD_STR` (left-to-right `str_concat`), str `+` (`str_concat`), `ITER_NEXT_NATIVE` of a leaf
`enumerate`/`zip` (inlined over list/tuple/small-range sources as in §3.5: every guard first
(type, no inline values, each source's type and exhaustion, the count staying immediate), then
every store (each source's state, then the count); fused rows written straight into the
`UNPACK` targets, control continuing at the loop's start pc after it; unfused rows into a
`NEWTUPLE` + `ASTORE`s, sunk unless the tuple escapes; other leaf sources through
`iter_next_leaf`). Exhausted range/list/tuple iterators (side traces at a loop exit) record the
exhaustion guards and the source release and fall through (`Pending::IterEnd`). Calls the
recorder neither inlines nor treats as leaves: builtin functions through `CALLG`; any other
callee (classes, bound methods, callable instances, functions the binder must handle,
`CALL_KW`) as one opaque `call_python`/`call_python_args` at depth 0 (inside an inlined frame the
core rolls back to the depth-0 call). Exact inline width-1 `str` indexing by an immediate int
normalizes negative indices and guards the bounds and storage layout before loading the code unit.
The unit indexes the runtime's rooted Latin-1 cache, preserving the identity of the indexed
character. `ord` on a direct cache load uses that unit instead of reading the character again.
Other exact `str`/immediate-int cases use `str_item` with a `MISSING` exit (`IndexError` or
allocation in the interpreter). Also `len`/`ord` of strs (`ord` of a typed one-character
width-1 str inline: guards `str.length == 1` and `str.state & 6 == 0`, `FLOAD str.data`,
guarded `CONV i64→int`),
`str.join` (`str_join`), `str % args` (constant positional template via `str_plan` and
guarded exact argument refs; otherwise `str_mod` or `CALLG`), `BUILD_TUPLE` (guarded `NEWTUPLE` +
`ASTORE`s), and `STORE_ATTR_DICT` appends (guard `used == index < limit` on `hdr.aux`, `ISTORE`,
then `FSTORE hdr.aux` with `used + 1`, `OBAR`). Class calls `Cls(args)` on the interpreter's Python-`__init__`
plan (metatype `type`, `Instance` family, `object.__new__`, not abstract): callee identity,
the class's `type.version` and metatype guarded, defaults bound, then a guarded `NEWOBJ` of the
class with no inline value bound and `Recorder::push_init_frame` at B + 2 (instance first).
A bound `method` of an exact function called with `CALL` (hoisted `m = obj.f`): the method
object's identity guarded, its `__self__` and `__func__` constants, the receiver at B and the
values shifted up one (the interpreter's `Receiver::Shift`), then `push_frame`; the method
object is guarded by type (`hdr.type == method`) and `FLOAD method.func` == the function, its
`FLOAD method.self` bound first, so a fresh method each iteration (a classmethod) hits too.
Class attributes and methods behind the `NoDict` shadow check (an instance with a `__dict__`
field) guard the instance's capacity (`hdr.aux & 0xff`) and `ILOAD(IREF obj, capacity +
field) == UNBOUND`. While attributes are inline, a nonzero `used` or `limit` also rules
out a materialized dict; a `used` guard can cover both method lookup and field access.
For materialized fields a `DPROBE` can locate the name in the current receiver's plain
dictionary. Its guarded load or barriered store uses that table's entry, not an index
learned from a different instance; unsupported keys and descriptors take the runtime path.
A named read on a materialized ordinary JS table may use a predicted physical entry
instead of hashing or pinning one receiver. Guard the plain-table certificate, a
cacheable keys word, entry stride and embedded/detached storage. For a registered
materialized shape, index a runtime-owned byte table for the name by `dict.plain_layout`.
A non-sentinel byte fixes the string's physical ordinal for that layout: load the value
word from the current entries pointer without a hash probe or per-layout side exit.
Otherwise check the predicted entry's live limit and key. A detached descriptor
must be non-null. Without a shared layout, a
non-interned inline Latin-1 key of up to eight bytes can match by length, width and
exact spelling. When the named site's PIC has seen another physical index, or a
side trace starts at this read, a nonconstant receiver instead probes the current
certified table with `dict_get`. The result stays boxed until consumed; changing
the slot or storing a different value type is not itself a property guard exit.
A detached certified receiver without a shared named-layout id instead probes the
live table from the root trace (`DPROBE` with the recorded immutable spelling).
The mode, non-null descriptor and index width are checked before following the
perturb chain. Only an identity hit succeeds; a same-hash different key, a missing
entry, or a descriptor mutation replays ordinary lookup. Changing an entry's ordinal
does not leave the trace. Mutation lowerings still require their original layouts.
No certificate or guessed index proves absence: a miss needs an
actual probe (or a guarded string layout), then a guarded prototype walk. A receiver
with string descriptors, user-comparable keys or a custom prototype cannot enter
the materialized-table path.

On a direct guard edge into inlined frames, restored object slots and unchanged fixed
root-frame inputs may inherit an exact header value or a child identity read from an
inline field. These are facts proved by the parent, not values seen while recording.
The child's references are captured at entry. A store to the same inline index on any
object invalidates the child relationship; an unknown write or call drops all such
facts. GC write barriers do not change type, inline layout or child pointers.

A side trace starting at a failed JS dictionary property guard can reuse a shared shape,
but not another materialized receiver's keys version. For an unshaped, nonconstant receiver
it probes the current table, still checking descriptors, the prototype and unsupported keys.
A bound inline or trailing field load guards its observed heap tag, number tag or singleton
(`None`, booleans, JS `undefined`) at the load. This one guard excludes `UNBOUND` and
supplies the typed value to subsequent users; a changed tag exits at the attribute read.
`LOAD_ATTR_PROPERTY`/`_GETSET` and `STORE_ATTR_PROPERTY` are the generic
`getattr`/`setattr` helpers at depth 0 (inside an inlined frame the call falls back). `LOAD_METHOD` of a `staticmethod`/`classmethod` (sites the interpreter keeps generic) is
resolved at recording (`mro::lookup_cached`, `attrs::shadow_check`, `descr::wrapped_callable`):
the receiver's type version (a class receiver: metatype `type` and its own version) and the
shadow check guarded, the wrapped callable to A and `NO_SELF` (staticmethod) or the class
(classmethod) to A+2. A `LOAD_METHOD` that finds an instance's own value (inline, or in its
dictionary) stages it with `NO_SELF`, as the interpreter does (a bound builtin kept in an
attribute: `self._is_owned = lock._is_owned`). A `LOAD_ATTR` of an exact native
`method_descriptor` of the receiver's type (no Python function) guards the method plan, then
binds it through the `getattr` helper (a `builtin_function_or_method`, as the descriptor's
`__get__` makes it). A `CALL_EX` of a native with a trace body and no probe, a `*` pack of at
most three items the trace reads and no `**` pack, calls the trace body with the items, as a
`CALL` does. `__slots__` fields of `Instance` receivers (`LOAD_ATTR_SLOT`/
`STORE_ATTR_SLOT` with an `Instance` plan) are `IREF obj, capacity + field` behind a capacity
guard (`hdr.aux & 0xff`); a store into an allocation of the trace stays `CALLG` (the sink
pass replays `IREF` stores as inline values). `BUILD_LIST` is a guarded `NEWLIST` with
`ASTORE`s through `list.items`. On an exact dict, or a dict subclass instance under its type-version guard (`dict.get`
consults no subclass hook), an identity hit for `dict.get(key[, default])` uses the same
guarded entry address as a subsequent update (§3) and a miss the `DPROBE` absence probe
(the default is the result); otherwise `dict_lookup` (row 35) guards the recorded outcome. If a loop recorded on missing keys keeps exiting because
those keys are now present, its anchor may retrain once on the filled table. Later changes
use ordinary side traces; global recording thresholds are unchanged.

In straight-line `len(s.split())`, the staged builtin `len` and the exact `str.split`
descriptor are guarded. If the intermediate temporaries die at the call, the recorder can
replace both calls with `STR_SPLIT_COUNT`; partial traces retain real intermediates. An
immediately preceding exact `str.upper` can also be dropped for ASCII: it preserves word
boundaries. Guards resume at the original producer, so a non-ASCII input still performs
Unicode uppercasing before splitting.

`sep.join(s.split(old))` (exact strs, one positional separator, nonempty) and JS
`s.split(old).join(sep)` (`sep` a string, `MOVE`/`LOAD_CONST`-staged, or absent for `","`)
are `s.replace(old, sep)`: with the same producer/consumer proof, the join call replaces the
group with `STR_SPLIT_JOIN`, so neither the list nor its pieces exist. The replacement is
literal; JS fuses only Latin-1 operands (the helper refuses others), where code points are
UTF-16 units, and the recorder re-guards the dropped `JS_LOAD_METHOD`'s proof that
`Array.prototype.join` is the builtin (a patched `join` exits). An empty Python separator
exits so the interpreter raises.

**Join plan** (`record/join.rs`). `sep.join(items)` (exact `str.join`, exact-str separator,
an exact list or tuple of more than `JOIN_MAX` items) and JS `items.join(sep)` (the
`ArrayJoin` leaf; an exact array without holes of two or more items; `sep` a str or absent
for `","`) record no join when every item is an exact str, there are at most 1024 of them
and the result has at most 16384 code points. The callee and the separator's identity are
guarded, then the items: a tuple by identity; a list by `LIST_ITEMS_MATCH` against a
trace-rooted tuple of the recorded items, which fails on any replaced item (an equal str
that is another object included), a changed length, or a JS hole (it reads as `undefined`).
A list qualifies only as a slot the loop frame holds across iterations (an `SLOAD`) in a
root loop trace; side, entry and stitched traces and inlined frames keep the call. The
result is the canonical empty str, or `NEWSTR` of the template joined at recording (JS:
`join_utf16`, so surrogates pair across parts as at run time) behind
`guard_unobserved_allocs`; unused it is sunk, at an exit or an escape `STR_COPY` makes a
fresh str. Every exit resumes at the join call.

A str whose content a trace fixes (a constant, or a `NEWSTR`) folds its content-only uses
at recording: `s.count(x)` of two such strs, `len(s.split())`, JS `s.split(x).length` with
`x` such a str (the count `JS_SPLIT_LENGTH` would return, else the call stays), and JS
`s.toUpperCase()`/`s.toLowerCase()` of at most 16384 code points: `s` itself when the
mapping changes nothing, as the method returns it, else `NEWSTR` of the converted str
behind `guard_unobserved_allocs`. The guards of the dropped call's method lookup and
callee stay.

For an indexed inline Latin-1 character or a present element of a dense JS array,
the unsigned `ABC length, index` checks the upper bound and rejects a negative index
(including the JS index parser's non-index sentinel) before addressing. A JS
lookup that recorded a miss cannot use its unsigned out-of-range guard to prove
nonnegativity: non-index keys can denote named properties.

`<`, `<=`, `>`, `>=` of two exact strs (`CMP_*`, `CMP_K`, `BR_CMP_*`, JS relational) record
without a step: against a constant one-character Latin-1 str or a char-table str, an operand
observed as one inline Latin-1 unit is guarded so and the units compare as `i64`s; otherwise
`STR_COMPARE` (Python's code-point order) or `JS_STR_COMPARE` (the runtime's UTF-16 order),
never one language's order for the other. Mixed types and str subclasses keep their path.

`x.lower() == y.lower()`, `x.upper() == y`, `x.casefold() != "k"` (exact strs, no
arguments, the second conversion's `LOAD_METHOD` directly after the first call, or the
equality directly after it) and JS `a.toLowerCase() === b.toLowerCase()` and its `==`,
`!==`, `!=`, `toUpperCase` and one-sided forms (`record/case_eq.rs`): with the producer and
consumer proof of `len(s.split())`, the comparison replaces the group with one
`STR_EQ_FOLD` and a guard of its observed outcome (the comparison's own guard then has
nothing left); its exits resume at the first conversion. The JS form re-guards the dropped
`JS_LOAD_METHOD`'s `String.prototype` lookup. A one-sided JS comparison can stage its
other operand through `LOAD_CELL` from the enclosing closure: the fused operation reads
the live cell as a guarded string, not a constant or a value cached at trace entry.
A changed kind or empty cell exits before the conversion. Both staging temporaries must
die at the comparison. A result kept in a local is not fused.

`s[a:b] == t` and `!=` (`BUILD_SLICE` of int or `None` bounds then `GET_ITEM`, or
`GET_ITEM_K` of a constant step-less slice, on an exact str; `t` a register or str constant)
become `STR_EQ_SLICE`, and `len(s[a:b])` becomes the clamped bounds' difference on
`str.length` (`access::unit_bound`, no call). JS `s.slice(a, b)` and `s.substring(a, b)`
(int or absent bounds; `substring` is a `CALLG` step whose callee the replacement guards)
followed by `===`/`!==`/`==`/`!=` or `.length` fuse the same way, the latter behind the
width guard of `.length` (no astral code points).

A `String.prototype.slice` `CALL_METHOD d, receiver, 0..2` followed immediately
by `JS_BINOP result, prefix, d, ADD` (or the constant-left form) can instead
emit `natives::JS_APPEND_SLICE(prefix: str, receiver: str, start: i64, end: i64)`
(`ALLOC`, returns `val`). `d` must be a temporary that dies at the addition;
a live slice, non-string prefix, coercive receiver or bounds keep both operations.
Method lookup, callee identity and native definition guards remain before the
group. The replacement guards both strings, int/undefined bounds, and the
volatile allocation-observer flag before allocation. Its guarded `UNBOX str`
rejects `MISSING` (active call instrumentation or allocation failure) and resumes
at the original call with the original operands. Signed ranges clamp in UTF-16;
a split pair, a boundary pair, or a slice narrower than its source has the same
stored code points and width as the two ordinary operations.

A short JS join whose pieces are nonempty inline Latin-1 strings can instead emit
`NEWSTRJOIN type, recipe` (guarded `str`). Length and representation guards precede
the exact-size allocation; the recipe describes the result's length and ASCII bit.
The backends take an unreleased size-class slot, initialize the unhashed `str` header
with `str.utf16_back = 0`, and replay up to five packed payload words including the
terminator. The collector marks its type pointer but skips field tracing for this
certified leaf; heap verification still traces the fields to check the certificate.
No safepoint separates a kept allocation from these stores. The refill
and exit constructors make the same zero-filled layout; sunk exits replay the words
into the private string before publishing it. A changed input shape keeps the normal
UTF-16 join, including surrogate decoding and append buffers.

A dying JS concatenation or all-string template of two to four parts can fuse with
another `+`, `.length`, or an exact string comparison. Further concatenation joins the
ordered parts at once. `.length` adds the pieces' UTF-16 lengths even if the seam
would combine two surrogate halves into one code point. A comparison reads the pieces
directly. The temporary must be dead even on both successors of a branch; allocation
elisions guard the heap's observer flag, and fused exits replay from the first join.
Regrouping strings that came from Python also guards that no surrogate pair is still
stored as two adjacent surrogate code points.


A counted JS loop whose whole body appends one invariant string, increments its
integer induction variable and branches back below an invariant integer limit can
append chunks of up to 128 pieces. The trace guards the remaining count and advances
the counter by the skipped iterations; the ordinary final increment, comparison and
poll retain their exit snapshots. No intermediate prefix or counter value can be read
by the skipped iterations. Instrumentation or a refused batch resumes at the first
addition with the original prefix and counter.

`len(s.encode())` and `len(s.encode("utf-8"))` (`string::builtin_utf8`: no registry or
error-handler lookup in any mode) of an exact str become `STR_UTF8_LEN` behind a `GE 0` guard;
a surrogate exits before the encode, which raises `UnicodeEncodeError`. Other codecs and an
`errors` argument keep the ordinary call.

Before an observer-sensitive elision, the trace guards a volatile byte load of the shared
heap's allocation-observer flag against zero. The heap outlives the trace. Neither a
record-time check nor an earlier guard (even in the same loop) substitutes for that load:
an intervening call or poll can enable observation after the trace was installed.

For repeated joins of exact strings, a specialization may reuse the joined **contents**,
not a Python string's **identity**. A mutable input sequence needs a contents guard;
identity and length cannot detect replacement of an item. A fresh result that escapes or
is exposed by deoptimization must still be distinguishable from earlier join results.

**Shared builtin intrinsics** (`record/calls/intrinsic.rs`). `CALL` and `CALL_METHOD`
guard the selected native and its definition word before lowering. A Python bound
method carries its receiver in the callable; an unbound descriptor checks the
receiver in the argument window. Rebinding the callable or leaving a guarded case
returns control to the language implementation, including its coercions and exceptions.

| Operation | Trace case |
|---|---|
| JS `startsWith`/`endsWith` with an integer position | A wide or dynamic affix uses one pure UTF-16 comparison of guarded primitive strings. Position clamping and matching a lone surrogate half follow the ordinary string kernel. |
| `startswith`/`startsWith`, `endswith`/`endsWith` | For inline Latin-1 strings, compare a guarded constant affix of up to eight bytes with at most two bounded loads. A dynamic JS prefix can fail on its first unequal byte, guarding both strings nonempty and inline. Python uses slice bounds; JavaScript clamps UTF-16 positions. |
| `find`/`indexOf` | Scan a bounded Latin-1 range for one byte. Exact-string JS `indexOf` without a position can return `-1` behind two guards: the text has only BMP units, and the needle has more code points than the text has units. Otherwise a dynamic needle uses the pure UTF-16 search helper, including surrogate halves and empty needles, without the JS call binder. |
| JS `includes(needle, pos?)` | With primitive strings and an integer or absent/undefined position, `js_str_includes` is pure. A nonempty Latin-1 needle can be searched in the stored units at all widths; only `indexOf` translates the hit to a UTF-16 offset. Other needles can match half of an astral character. Object needles keep `IsRegExp` and coercions in order. |
| JS `slice(start?, end?)` | With a primitive receiver and integer or absent/undefined bounds, `js_str_slice` is an allocating call with published roots, not a coercive JS leaf. It resolves relative bounds against the UTF-16 length once, preserving lone surrogate cuts. Only a proven dying slice may be elided: a slice held across a `RegExp.test` and a branch remains a real string on either exit. A receiver of one-byte units (its width guarded) has its bounds clamped in the trace, specialized on their observed signs, and calls `js_str_range` with `lo <= hi <= length`. |
| `chr`, `fromCharCode`, `fromCodePoint` | One immediate integer in `0..256` indexes the runtime character cache. Wider and variadic calls retain their distinct contracts. |
| `ord(s[i])`, `codePointAt(i)`, string `.at(i)` | An in-range Latin-1 index reads a byte or its cached character. JavaScript must not treat surrogate halves as independent code points in `codePointAt`. |
| JS `charCodeAt(i)` and string `.length` | An exact string with a known simple UTF-16 layout guards `str.utf16_back` against the unknown sentinel. Its unit length is its point count plus one if the word is nonzero. A BMP hit before or after the unique astral uses the same bounds-checked load across inline widths; a Latin-1 halfword load includes at most its terminator and masks off its high byte. Prefix loads respect the backing's initialized extent. Both surrogate halves and out-of-bounds `NaN` have separate guards. Multiple astrals and unknown layouts use pure `js_utf16_unit` / `js_utf16_len`, with no allocation, coercion or JS callback. A non-integer argument retains JS conversion, and replacing the method invalidates the call guard. |
| JS `charAt(i)`, `at(i)` (`JsLeaf::StringCharAt`/`StringAt`, `record/calls/js_leaf.rs`) | An immediate index in range of an inline Latin-1 string loads the cached character with the `s[i]` proof, so `s.charAt(i) === "c"` makes no call. A recorded miss on a string of width at most 2 guards the miss (`at` adds a negative index to the length) and yields `""` or `undefined`. A missing or non-integer index and wider strings call `JS_LEAF`. |
| Array `includes`, `indexOf`, `lastIndexOf` | The baseline native site and trace guard the selected builtin. Read ordinary dense slots without callbacks, comparing numeric representations including signed zero (NaN matches only for `includes`). For integer needles on short, stable arrays, guarding length and every slot permits a packed lookup instead of a scan. Other number needles on a dense exact array (zero `hdr.aux`) pass the item words, length and the boxed needle to the read-only scans `js_dense_includes` (a `bool`) and `js_dense_index` (the index or -1), which compare immediate words first and float items numerically. Omitted and explicit `undefined` starting positions are distinct for `lastIndexOf`. Holes, accessors and observable coercions take the original call. |
| Array `shift`, `unshift` | Short fixed-length dense shifts move slot words directly in IR and publish the new length before the next bytecode. Otherwise move the overlap once; the items pointer stays at the GC buffer base. Compiled unshift requires spare capacity, ordinary writable elements and a prototype chain without indexed properties. A declined operation has not yet written anything. |
| `substr(start, length)` | Immediate bounds on Latin-1/BMP strings normalize to a code-point range for the substring kernel. Wider strings keep UTF-16 slicing. |
| `substring(start, end)` | Integral or omitted bounds clamp and swap in the UTF-16 substring kernel, which also handles surrogate halves. A directly consumed substring can still fuse with its consumer. |
| `parseInt`, `Number.parseInt` | Scan the primitive string's digit prefix in its stored character width. Immediate Numbers with a decimal radix are unchanged. Object coercions stay in the native. |
| `atob`, `btoa` | Primitive Latin-1 strings go directly to the allocating web base64 kernels. Decoding uses the forgiving web alphabet, padding and whitespace rules; errors remain `InvalidCharacterError`. |
| `Bun.escapeHTML` | A primitive string goes directly to the allocating HTML escaper. Clean strings are returned unchanged; other inputs use the native's `ToString` coercion. |
| Array and typed-array `.at(i)` | Reuse indexed loads after normalizing an in-range integer against length. Arrays guard dense storage; fixed-length numeric typed arrays also guard class, flags and live backing. Holes may need inherited reads. Detached and out-of-bounds typed arrays exit to the native method's `TypeError`, even when the requested index would be absent. |
| `DataView.prototype.get*` / `set*` | Guard an exact fixed-length view, its live backing and an in-range integer byte offset. Inline unaligned loads and writable stores apply the same Number conversions as typed arrays and use `BSWAP` for non-native byte order. A boolean endian slot selects either order; omitted means big-endian. Float16 and BigInt use specialized conversion helpers; coercion, length tracking and invalid views take the original call. |
| `new TypedArrayKind(length)` | After guarding the registered constructor and its versions, a small immediate length uses `NEWTYPED` from the unreleased size-class grant. Dynamic immediate lengths guard the inline limit and initialize the empty view's entire geometry before publication. Refill and snapshot materialization construct the same zeroed view; exits replay its geometry stores before exposing it. Other callback-free primitive lengths use `js_new_typed_array`. Small fixed storage is inline in the view's non-moving GC allocation. Before publishing `.buffer` or exporting a persistent raw address, promote those bytes to a pinned cell. Larger private storage is already pinned and the view accounts for it until its canonical `.buffer` is published. Neither case changes view geometry. Resizable/growable buffers reserve their `maxByteLength` in the backing cell; the wrapper stores no duplicate capacity. Invalid lengths, allocation failure, objects and other constructors replay at the call site; no user coercion is repeated. |
| `Atomics.load`, `store`, `add`, `sub`, `and`, `or`, `xor`, `exchange`, `compareExchange` | Guard a live integer view and an in-bounds immediate index, then resolve the element address in IR. Aligned Number elements use sequentially consistent `ATLOAD`, `ATSTORE`, `ATADD`, `ATSUB`, `ATAND`, `ATOR`, `ATXOR`, `ATXCHG` and `ATCAS`. These are ordered effects even when unused: potentially aliased byte loads are invalidated, not view metadata. BigInts use `js_atomic_bigint` / `js_atomic_bigint_store`. Stores return the original int Number or BigInt, not the wrapped element. Coercions, unaligned Number elements and invalid views stay with the native. |
| Typed-array `.fill(value, start?, end?)` | For integral Number operands `js_typed_fill` resolves bounds against the live writable Number view and writes its element bytes, returning the original receiver. The store invalidates aliased reads. Detached, out-of-bounds and immutable views decline before writing. |
| Typed-array `.set(source, offset?)` | The trace resolves live typed-array spans and guards the destination bounds before copying. Coercive offsets and invalid spans fall back before copying, so the native method can coerce the offset before bounds validation. Different element kinds convert; overlapping typed views preserve the original source. An exact array must be dense and contain only primitives of the destination's content type before any store. |
| Typed-array `.copyWithin(target, start, end?)` | A checked writable span and integral bounds feed an overlapping-safe move. Returns the receiver; the store invalidates aliased reads. |
| Typed-array `.slice(start?, end?)` | Guards the receiver's constructor and inherited species getter, then allocates a builtin view and copies the selected elements into private fixed backing. The result publishes an independent `.buffer` when needed, promoting inline bytes as for the length constructor. |
| Typed-array `.subarray(start?, end?)` | Uses the same species guards but allocates a view that shares the backing cell and canonical buffer with the receiver. If the buffer cannot replace its cell, the view borrows the cell through its traced buffer edge. Without a guard that the buffer is already published, the helper may promote the receiver's inline bytes. That path is a store effect and later accesses reload `jsta.cell` and `backing.data`. A length-tracking view over a resizable `ArrayBuffer` stays length-tracking when `end` is omitted. |
| Typed-array `indexOf`, `lastIndexOf`, `includes` | With an integer or omitted fromIndex on a fixed-length view in bounds, the class, flags and live guards of `.at(i)` address the elements in IR. `js_typed_search` takes them, the count and the boxed search value, which it compares without coercion: it maps the value to the element bits of the kind (a float zero matches both zeros; NaN only for `includes`, element by element) and scans 64 bytes per step (`memchr`/`memrchr` for byte kinds). The index or -1 narrows to an int; `includes` compares it with zero. A view that went out of bounds exits, and the method throws. |
| `Bun.indexOfLine(buffer, offset?)` | With an integer or omitted offset and a typed array guarded as for `indexOf`, `js_index_of_line` runs `memchr` for `\n` over the view's bytes. `ArrayBuffer`, `DataView` and length-tracking views keep the native. |
| `Buffer` and text codec byte views | The class, fixed length, live bounds and private unexported backing are guarded, then the byte address and count are loaded in IR. `ArrayBuffer`, `DataView`, Python exporters, shared storage and length-tracking views keep the native. |
| `ArrayBuffer.isView` | On a known typed array or `DataView`, the exact class proves the brand even when its backing is detached. Other values keep the native. |
| `Buffer.equals` and `Buffer.compare` | `js_byte_compare` compares the two guarded byte intervals without allocating. |
| `Buffer.copy` / `copyBytes` | `js_byte_copy` receives the destination address after clamping and copies the source interval with overlap allowed. |
| `Buffer.alloc` with a byte pattern / `fillPattern` | `js_byte_fill` repeats the pattern with overlap allowed. It returns the original receiver. |
| `Buffer.indexOf`, `lastIndexOf`, `includes` | `js_byte_search` searches a guarded byte needle; `js_byte_search_ascii` borrows a guarded ASCII needle directly and `js_byte_search_text` encodes other strings to UTF-8. |
| `Buffer.byteLength(str)` | `js_byte_utf8_len` computes the UTF-8 size of a guarded string without allocation. |
| `TextDecoder` streaming boundary / `utf8CompleteLength` | `js_byte_complete` reads only the end of the guarded byte interval. |
| `Buffer.toString` and `TextDecoder.decode` | `js_byte_decode` allocates the decoded string from the guarded byte interval and already-evaluated flags, including UTF-8 fatal and BOM handling. UTF-8 replacement decoding writes compact string units without an intermediate heap UTF-8 string. |
| `Buffer.from` and `TextEncoder.encode` | `js_byte_encode` allocates the byte array from a guarded string in the selected format. `js_byte_encode_buffer` allocates the builtin Buffer directly, but declines construction that could run user code. |
| `TextEncoder.encodeInto` and `Buffer.write` | `js_byte_encode_into` writes whole scalars within a guarded writable byte interval and allocates the count pair. |
| `Array.isArray`, `isinstance(x, list)` | The exact array tag proves the JS brand. List-backed `arguments` and proxies keep runtime brand checks. Python uses the `isinstance` class/MRO guards. |
| `Function.prototype.apply`, `Reflect.apply` | Short dense arrays and unmodified `arguments` guard their length and load their own elements. Fixed live numeric typed arrays also guard the intrinsic `length` lookup. The argument refs enter a simple JS function's call window, or a guarded native leaf or typed signature. Null or undefined supplies no arguments only to `Function.prototype.apply`; observable reads keep the native. |
| Non-strict ordinary `this` binding | Only a function with a receiver binding emits the in-place `JS_UNARY SLOPPY_THIS` in its prologue before parameter defaults. The interpreter and baseline pass through proven object receivers without a call or a write. Threaded `ENTER` can skip the adjacent binding when it has nothing to do and no instruction hook observes it. Direct and inlined calls, including `call` and `apply`, pass the raw argument. A nullish receiver uses the callee frame's realm global, guarded objects pass through, and other receivers use a helper shared with the interpreter's `ToObject` path. Strict and lexical receivers are not normalized. Inherited accessors keep the original receiver, including on primitives; a string index miss uses the same guarded prototype walk as an array hole, falling back when it may invoke a getter. |
| `is_integer`, `isInteger`, `isSafeInteger` | Immediate integers are integral and safe. Floats compare with their truncation and a finite or safe magnitude bound. JS nonnumbers return false without coercion. |
| `Object.is` | Immediate Numbers compare in IR, with signed zero distinguished and all NaNs equal. Boxed nonnumbers use SameValue without coercion. |
| `Math.pow` | Shares the Number lowering with `**`. Small exact powers stay in IR, and guarded inputs that need no JavaScript special cases call the platform power function with unboxed doubles. |
| `Math.sign` | Ordered comparisons select −1, 1, or the original zero or NaN. |
| `Math.hypot` | Numeric operands use a scaled norm; infinity wins over NaN. Wider calls update the scale and sum without an argument pack. |
| `Math.random` | Advances the realm's GIL-protected xorshift128+ state with ordinary memory operations, even when its result is unused. Unrolled draws can forward both words, but state is committed before any exit that can observe the draw. The seed and 53-bit output follow JSC; the same seed gives the same sequence in every tier. AArch64 fuses conversion and the exact binary scaling into a fixed-point conversion. |
| `int.bit_length()`, `Math.clz32` | `CLZ` uses the absolute widened Python magnitude or the JS `ToUint32` input. The Python low-bit idiom `(x & -x).bit_length()` uses `CTZ` and yields zero for `x == 0`. |
| `Bun.stripANSI` | An exact string without an ESC or C1 introducer returns the original string after a pure scan. The dirty path calls the allocating escape remover. |
| `Bun.stringWidth` | An exact string uses a pure display width helper with default options, or reads live options under a literal-shape guard. Observable options and input coercions stay in the native call. |
| `Bun.hash` | An exact string, a non-shared exact `ArrayBuffer`, or a guarded live typed-array span with an immediate or omitted seed reaches Wyhash and allocates its BigInt in an `ALLOC_RAISE` helper. |

`JS_LOAD_METHOD` on a typed array, exact or a subclass instance (`Buffer`, `class X extends
Float64Array`), can put the pinned method (an unbound native of the kind or
`%TypedArray%.prototype`, or a JS method of a subclass prototype) and the actual receiver in
the call window; a `length`, `byteLength` or `byteOffset` read of a fixed-length view reads
the live view fields. Both follow `typed_array::member_plan`: the trace checks the receiver
class version, the flags byte (no replaced `[[Prototype]]`), no own property of the name
(the subclass instance's `__dict__` field read in place, else the payload's expandos), and,
for a member past the subclass prototypes, the kind prototype's keys and parent. Changing
any lookup that would select another member exits before the call. The baseline tier
compiles the interpreter's single `TypedMember` way with the same guards, declining a
receiver with an own property table. A property read still yields the bound method; a loop
over different instances need not allocate or guard a bound wrapper.

An instance of a JS class extending `Array` (`array_subclass_items`) reads `length` and
present elements, and overwrites present elements of dense storage, as an exact array does,
under a guard of its class; misses and other stores keep the interpreter. A named read or
method load guards the class version (which pins the prototype views of the class chain,
`js_runtime::view_chain_member`), the header's own-properties flag (clear, or set with a
plain own table read after the item buffer and probed for the name's absence), then takes a
view member as a constant or follows `Array.prototype` with `chain_property`'s guards. The
interpreter's `Plan::ArrayMember` and the baseline tier check the same facts; the baseline
tier declines a receiver with own properties.

String repetition shares a runtime kernel rather than a trace opcode. For an exact JS
string and a nonnegative immediate integer count the trace emits `CALLA js_repeat`
instead of stepping the interpreter. It enforces the UTF-16 length limit and materializes
the result; other counts keep the language's coercion and error behavior. Python copies
the source at its stored width and doubles the initialized prefix. JS uses that same
path unless UTF-16 decoding joins surrogate halves.

**JS array membership.** A hit of `includes(x)` by identical boxed bits in a small
dense array can guard one in-bounds slot against live `x` and return `true`. A changed
slot exits before the call; it is not proof of absence. Holes and own descriptors are
excluded before skipping earlier indexed gets. Other hits and misses keep SameValueZero.

Empty `new Map()` and `new Set()` can construct the public instance and its private
table directly after the table type has been initialized. Both allocations remain fresh.
The trace guards the intrinsic, exact registered constructor, class/metaclass versions
and the current callable of the `__new__` staticmethod wrapper; allocation observers
or non-default hooks keep the normal call path. An iterable is never consumed here.

**JS `Map`/`Set` leaves** (`record/calls/js_leaf.rs` `on_table`, `access::js_table`,
`helpers::natives`). A `get`/`has` (Map) or `has` (Set) whose observed probe is short and
decided by bit identity is probed inline instead (`access::js_collection_probe`, guarded on
the table's published buffer version). Otherwise a recorded `get`/`has`/`set`/`delete`/`add`,
`keys`/`values`/`entries` or `size` on an exact `Map` or `Set` (in a slot, or a bound
receiver as a rooted constant) whose table exists guards the receiver's `hdr.type`, its
inline capacity (`hdr.aux`, where its trailing fields start), `ILOAD`s the table from
`JsLeaf::TABLE_FIELD`, `UNBOX`es it to `obj` and guards its `hdr.type` to be the private table
class (only the table allocation instantiates it). A pristine native `size` getter
loads the live count at its byte offset from this guarded table. For `has` or `get`
on an empty table, that same count guarded zero decides absence for any key, with no
hash, key-type guard or native call. Integer probes on populated tables mix
the signed numeric payload; exact dict/list/tuple/function keys mix their complete
tagged `Value` bits, not the payload address alone. String probes use the already mixed
cached content hash. Occupied slots may name dead entries: only `EMPTY` ends a miss. An insertion
may reuse a hole only after proving there is no equal live key farther along the
probe chain. At most three quarters of the slots may be occupied.
The `JS_TABLE_READ` (LOAD),
`JS_TABLE_STORE` (ALLOC RAISE STORE STORE_DICT), `JS_TABLE_DELETE` (STORE STORE_DICT) and
`JS_TABLE_ITER` (ALLOC RAISE) rows then take `(th, leaf, table, key, value)` and only
normalize the key and touch the table (`JsLeaf::run_on_table`): `UNBOUND` (before any
effect, guarded `NE`) declines a key beyond `i128`; a set or add returns `None` and the
instruction's result is the receiver. A direct `it.next()` reads the live method: the
trace guards its identity and definition and the receiver's exact iterator class before
calling `JS_TABLE_ITER_NEXT`. The Map and Set prototype methods require their respective
brands; a borrowed method on the other brand must throw. Any other receiver of a collection method (a subclass
instance, a collection without its table) takes the generic call.

An inline probe's outcome guards (a `get` hit, a `delete` hit or miss) take `SNAP_BRANCH`
snapshots: the program branches on the outcome, so their side traces are its other paths,
outside the per-site side cap. `has` of a key the probe decides exactly (anything but a
word-sized `BigInt`, whose hash-decided hit is checked by value) is the probe's hit as a
`bool`, with no guard. `delete` of the key `js_table_first` read at the head of the same table,
with no `CALLS`/`CALLA`/`CALLG` since (`map.delete(map.keys().next().value)`, an LRU eviction),
is `JS_TABLE_DELETE_FRONT` (STORE STORE_TABLE): the oldest entry goes without a probe.

JS counter idioms are one step for hit and miss alike (`record::js::counter`). On an exact
`Map`, `map.set(k, (map.get(k) ?? 0) + 1)`, `|| 0` and `map.has(k) ? map.get(k) + 1 : 1`
(the set's callee guarded as the builtin, the `has` variant's `get` by the class version and
no own properties) become, while the key hits and the site is not refused, an inline hit (the
`TPROBE`, its hit guarded under a `SNAP_SPECULATED` snapshot, the entry's int `ADDOV` 1 stored
back), else `JS_TABLE_INCREMENT` (`JsLeaf::MapIncrement`, ALLOC RAISE STORE STORE_TABLE): an
int value plus one, or a new last entry of 1. On an exact JS object with a
string key, `o[k] = (o[k] || 0) + 1` and `?? 0` become `JS_OBJECT_INCREMENT` (ALLOC RAISE STORE
STORE_DICT, `js_runtime::data_increment`), which itself checks the object (no watchers, a
present key writable data, an absent one on no prototype, the object extensible). Both return
the new count, unboxed under a guard: `UNBOUND` (nothing changed: a value that is not an int,
a count past the int range, a receiver or key the step does not take) exits before the first
instruction of the idiom. The recorder records that instruction as the step and the read's
and the sum's registers as the count less one and the count, then skips the idiom's other
instructions while the interpreter runs them.

### 6.2 Allocations in traces and the GC

`NEWTUPLE`/`NEWLIST`/`NEWOBJ` always carry the guard bit (verifier). Each one's snapshot
resumes at the bytecode that allocates. Between that snapshot's first instruction and the
allocation, nothing changes state the interpreter sees: no store except into an allocation of
that stretch, no `CALLS`/`CALLG` (verifier). An exit through it therefore re-executes the
bytecode, and the interpreter raises `MemoryError` itself. A recorder lowering of a bytecode
that both allocates and stores (an `ITER_NEXT` row) emits all guards, then the allocation,
then the stores.

- **Sunk** (§5.6): no code; the guard bit is ignored. DCE removes an unused allocation despite
  its guard.
- **Not sunk:** the backend calls `alloc_tuple(th, n)`, `alloc_list(th, n)` or
  `alloc_object(th, class, n)` (`ALLOC` effects; `th.pc`/`th.base` published first). Then it
  compares the result with `MISSING` and branches to the allocation's exit; the helper returns
  `MISSING` and clears the pending exception on failure. The new object has every item or inline
  slot set to `None`: another GC point may come before the trace's initialising stores. A
  write barrier on those stores is dropped only when no GC point lies between the allocation
  and the store (§10, `barrier_new`).
- **GC rule:** the allocation is a GC point like every `ALLOC` call (`CALLA`, `CALLS`,
  `CALLG`, and the exit handler's materialisation). docs/contracts/gc.md "Native locals are
  roots" is the rule that keeps a trace's references alive. Any aligned word in the native
  stack range or in a callee-saved register keeps the object it points into alive, whether
  the word is a NaN-boxed `Value` or a raw (also interior) address. The collector is
  non-moving, so nothing is updated. Backends meet the rule as follows (checked in
  `asm/mod.rs` `Asm::call_result`, `asm/arm64.rs` `alloc`/`barrier`/`CALLG`, `asm/x64.rs`):
  - every call first evicts the call-clobbered set (`evict_set(SCRATCH)`). A reference live
    across the call is then in a callee-saved register or in a spill slot of the per-entry
    spill area, which is on the native stack below the `x2_jit_enter` frame (§7.5);
  - the `OBAR` cold path pushes the live call-clobbered registers onto the native stack;
  - an exit spills every register into the `ExitState` on the native stack.

  No reference may live only in a call-clobbered register across a call, and none may live in
  memory the scan does not cover (a Rust heap buffer, a thread-local). Trace constants are
  rooted by the trace's root range. `--gc-stress` (a collection at every allocation) is the
  test of this rule.
- **Slots the collector clears.** A collection also clears the loop frame's slots that are not
  live at the published pc (`ir::snap::published_pc`). A trace must not `SLOAD` such a slot
  after a helper call or allocation that does not keep it, unless a `CALLG` (write-back plus
  stepped instruction) has redefined memory in between. `ir::verify::verify_gc_slots` checks
  this in debug builds with `X2_JIT_VERIFY_SLOTS=1` (`compile.rs`). `CALLG` itself is no
  collection point for the check: the interpreter step keeps what it reads.

### 6.3 Typed native calls (`helpers::typed`, `record/calls/typed.rs`, ADR 0184)

A native whose `MethodDef` carries a `NativeSig` (`objects::native_sig`) gets a row of the
call table the first time a recording calls it (`helpers::typed::native`): name the
definition's name, `addr` the entry, `args` from the sig, `ret`/`result` from its result
kind, `effects` from its effect set. The rows follow the static helpers (`helpers::is_native`)
in one process-wide, append-only table of `0x8000` rows (call ids are IR literals):
`helpers::table()` returns every row written so far, a slice taken earlier stays valid, and
no row is ever changed or removed, so ids stay valid across trace flushes for the process
(every engine shares the table, as it shares the static rows). A sig whose arguments need
more registers than the C ABI has (arm64 8 + 8, x86-64 6 + 8; the thread counts) or that
declares `THROWS` without a `Value` result gets no row; its calls keep the generic paths.
`--jit-dump=ir` writes these calls as `call:131:atan2` (§8); the asm listing names every call.
`Array.prototype.sort(compare)`, `toSorted(compare)` and `String.prototype.localeCompare(that)`
have `Value,Value → Value` entries. All can enter JS (comparators, coercions and cold
default-collator initialization), so they carry `CALLBACKS | THROWS`. Primitive
strings and a warm default collator take no guest calls. Explicit locales or options use
the full boxed entry; the same collation kernel backs `Intl.Collator.prototype.compare`.
Native-to-guest calls and their return protocol: [baseline-tier.md §8.2](../design/baseline-tier.md#82-returns).
Runtime natives declare sigs too: a JS async generator's argumentless `next()`, `return()`
and `throw()` are `Value → Value` entries with `CALLBACKS | THROWS` (serving the request
resumes the generator's body), so a trace calls them directly after the receiver's type
guard that `JS_LOAD_METHOD` already recorded; a call with an argument keeps `CALLG`.
The native `node:util/types` predicates take one boxed `Value` and return `Bool`. Native
payload/element-kind tests use `CALLN`; predicates that read a runtime type, code flags or
wrapper field use `CALLL`. The two `internal:types` Python inspection predicates keep their
fallible Python attribute protocol on the slow path and use `CALLS` with `ERRCHK`.

Own-property builtins take boxed values and use `CALLBACKS | THROWS` for their general
typed entries (property keys can coerce and proxies can trap). On exact plain storage a
shape or keys-version guard pins `hasOwn` and string-key data descriptors; the latter
still load the current value and create a fresh sinkable dict. Compact literal enumeration
uses a fresh `NEWLIST` of guarded template keys in JS order; dense arrays guard their
header and length. A native method invoked via `Function.prototype.call` can use its
intrinsic or typed entry after guarding both definitions and the receiver convention.
Callable expandos and replaced methods keep the ordinary lookup path.

Constructor static data reads guard the class identity and version; a staticmethod or
classmethod wrapper reloads its callable field. A method load from that specific wrapper
guards an exact function by identity and its current code/version, so an inlined call
can address the function's closure cells directly; their contents are still live.
Other method loads guard the callee's `this` convention. A JS RegExp literal uses a constant
recipe, not a constructor call. The typed entry populates the realm's weak recipe cache;
a trace of a warm constant recipe roots the compiled payload directly and initializes a
fresh instance with the original source, flags and zero `lastIndex`. If it does not
escape, those same trailing fields can be restored on an exit instead. Allocation
observation and class-version changes use the normal guards. String trim, case conversion, indexing, slice
and `padStart` have boxed typed entries for their common arities; they declare callbacks
because borrowed receivers and arguments may run JS coercions.
A native definition’s specialized intrinsic or guarded JS leaf takes precedence over its
typed entry: e.g. a primitive string split can fuse with the following join, while a
RegExp separator falls through to the typed callback-capable split. Bytecode-window
fusions require the original direct call, not an inner target of `Function.prototype.call`.

A non-global, non-sticky `RegExp.test` with an already compiled single-range
predicate uses a pure boolean scan. The call guards the selected `test`, the
receiver's exact class and version (intrinsic `exec`), its empty instance dict,
its compiled payload identity, an integer `lastIndex` field and a string subject.
A changed program, property lookup or observable coercion exits before the
test. No `Symbol.split`/`replace` protocol proof is used. ASCII and storage
width give upper bounds on every unit; wider storage alone is not proof that
the input contains a wide character.

A dynamic key hitting a data property of a prototype with unrelated accessors (such as
`Object.prototype.__proto__`) guards the key's contents and that prototype's descriptor
version. Reads still load the live value; misses continue to use dynamic presence guards.

For a computed string **store** on a metadata-free exact dict, inherited writable data
and an inherited miss both allow the same own write. The default prototype's keys version
pins its exceptional descriptors (accessors and non-writable data). With no exceptional
string name there is no prototype probe. With one, a different string length proves
inequality; equal lengths require a content comparison, not an identity comparison.
Several exceptions retain the prototype absence probe. Guards precede the own write, so
an intercepted name exits before invoking a setter or throwing. The ordinary dictionary
store preserves the original equal key, insertion order, growth errors and GC barriers.

**Arguments** (`ArgKind`). `Value` → `Val`; `F64` → `F64`; `F32` → `F32` (a `flt` ref, rounded
by the backend into the single-precision argument register: `fcvt sN, dM` / `cvtsd2ss`);
`Bool`, every integer kind and `Ptr` → `I64`, a 64-bit integer the recorder proved in the
kind's range, so already sign- or zero-extended as the callee expects.

**Results** (`RetAbi`, the backend's conversion right after the call, in the result
register, with only call-clobbered scratch registers):

| sig result | `ret` | conversion |
|---|---|---|
| `Void` | `nil` | none; the recorder writes `undefined` (JS code) or `None` (Python code) to the destination |
| `Value` | `val` | none |
| `Bool` | `bool` | the low byte zero-extended |
| `I8` `I16` `I32` `U8` `U16` `U32` | `int` | sign- or zero-extended from the width, shifted left 17 (`sbfiz`/`ubfiz`; `movsx`/`movzx`, `shl`) |
| `I64`, `U64`, `Ptr` | `val` | the boxed immediate when the value is in the immediate range (signed 47 bits; unsigned below 2^46), else the nearest float (`scvtf`/`ucvtf`; on x86-64 an unsigned value with its top bit set converts halved with its low bit kept, then doubled) |
| `F32` | `flt` | widened exactly, then as `F64` |
| `F64` | `flt` | a NaN replaced by `Value::from_f64`'s (its sign over `0x7ff8_0000_0000_0000`): C code may return any NaN payload; a canonical result needs no NaN check where it is boxed (§2) |

**Effects.** `PURE` → none (`CALLN`); `READS` → `LOAD` (`CALLL`); `WRITES` → `STORE LOAD`
(`CALLS`); `ALLOCATES` → `ALLOC` (`CALLA`, or `CALLS` with a store); `THROWS` → `RAISE`
(the result is `val`, `ERRCHK` follows); `CALLBACKS` → `ALLOC PYTHON STORE LOAD` (`CALLS`),
and the recorder follows the call with `exc_pending` + `ERRCHK`; `YIELDS` (the call may
release the GIL: a native lock's wait, a long buffer) → the same effects without the
`exc_pending` check, a leaf declaring it only at inline depth 0 with no unpublished cell. The obligations each class
puts on the sig's owner and what the optimiser does with it:

- **Pure** (`CALLN`): the result depends only on the arguments, and the entry reads no
  memory compiled code or other code may change (an immutable object's contents behind a
  `Value` argument are fine). CSE shares two calls with the same arguments, the loop
  optimiser hoists an invariant one into the pre-roll, DCE removes an unused one, and a
  deferred store (§5.10) stays pending across it. No snapshot, no `pc` publication; the
  collector cannot run.
- **Read-only** (`CALLL`): reads memory a store may change, nothing else; never raises,
  allocates or reads volatile state (a clock is `WRITES`: two reads must not be shared). It is
  a load for `opt::mem`: shared until a call that may store or a `CALLS`/`CALLG`; deferred
  stores are written before it (`opt::defer::observes`); no `pc` publication.
- **Allocating** (`CALLA`, publishes `th.pc`/`th.base` from the snapshot taken before it): a
  collection point (§6.2): the backend clears dead roots before it and keeps every live
  reference in a callee-saved register or a spill slot; never shared or hoisted; deferred
  stores are written before it; a load forwarded across it stays valid (it writes nothing the
  trace reads).
- **Writing or running callbacks** (`CALLS`): every mutable load is reloaded after it,
  deferred stores are written before it, sunk allocations it reaches through arguments are
  materialised (an argument escapes), and the recorder re-checks its version dependencies at
  the loop header (`deps_stale`). A callback may run JavaScript, so the typed path is taken
  only at inline depth 0 (frames above exist only in the snapshot), and with `pc`/`base`
  published; an exception it leaves pending (`th.exc`) raises out of the call through
  `exc_pending`'s `ERRCHK` exit, the entry's result discarded.
- **Throwing** (`RAISE`, publishes): `ERR` with the exception pending exits through the
  `ERRCHK`'s own snapshot at the call (§5.4), which the interpreter unwinds from.

Guards before the call use the instruction's snapshot, whose exit re-executes the call in the
interpreter (nothing has happened yet); after it the result is in the destination slot like
any instruction's.

**Recorder** (`record/calls/typed.rs`). At `CALL` and `CALL_METHOD` (before the `JsLeaf`,
`TRACE_NATIVE` and `TRACE_FOREIGN` paths; Python and JS code alike) of a native function or
method descriptor whose definition has a sig:
- the call passes exactly `sig.args.len()` positional values (no keywords), the window the
  interpreter gives the boxed body's `args`: a method descriptor's receiver and a JS
  prototype method's `this` first, a builtin function's bound `self` never;
- each value is one the typed entry may receive without coercion, as far as the trace
  converts it exactly: `Value` anything; `Bool` a bool; `F64`/`F32` an int or a float; an
  integer kind or `Ptr` an int, or a float whose value is an integer below 2^46 in magnitude,
  inside the kind's range (`U64`/`Ptr` below 2^63). Otherwise the call takes the generic path.

It emits: the callee's identity guard; `FLOAD native.def` on the rooted callee guarded `EQ`
the recorded definition. Iterator advances and other unrelated field stores preserve this
load; a call that can replace the definition (`bun:ffi` library close) invalidates it.
Next: a method descriptor's receiver type (`hdr.type` for an `obj`; other kinds are exact
by their tag); per argument its kind guard (the typed `SLOAD`), `CONV int→flt` for a float
kind, `UNBOX bool` for `Bool`, and for an integer kind `CONV flt→int` (guarded: integral and
immediate) of a float, `CONV int→i64` and `GE`/`LE` guards on the kind's bounds; then the call
(`helpers::call`).

For definitions tagged `IsFinite` or `IsNan`, the recorder skips the call-table row.
After the callee and argument guards, an immediate int gives `True` or `False` respectively.
For a float the recorder guards the observed outcome of `abs(x) < +∞` or `x != x`; the
negation of the finite check accepts unordered comparisons, so NaN is never finite.
A changed outcome exits at the call. No coercion runs on this path.

**Baseline tier** (`baseline/{arm64,x64}.rs` `typed_native`). A `CALL_NATIVE` site with a
`NATIVE_FUNCTION` plan and a `CALL_METHOD_NATIVE` site whose cached callee (compiled from the
site's state) has a sig and the site's argument count, after the site's own guards: the
callee's definition word compared with the compiled definition, each window value's tag
checked and converted as the recorder does (an integral float by `fcvtzs`/`cvttsd2si` and
back, unordered or saturated values refused), `pc`/`base` published unless the sig is pure or
read-only, the entry called, `ERR` (`THROWS`) and a pending `th.exc` (`CALLBACKS`) left by the
raise exit, the result boxed as above into the destination, and, unless pure or read-only,
the tier's allowed byte checked as after every native call. A failed check takes the site's
generic native call. A `CALL_NATIVE` of a method descriptor stays generic (its receiver is not
guarded there).

**Baseline leaf calls** (`baseline/{arm64,x64}.rs` `leaf_native`, `plan::leaf_window`). The
same sites, when the cached callee declares a leaf (`MethodDef::as_leaf`) its arity fits and
no typed entry answered: the callee's definition word compared with the compiled definition,
`pc`/`base` published unless the leaf is pure or read-only, then one helper call with the
callee and the call window. The helper declines (`UNBOUND`, nothing ran; the generic call
follows with the callee reloaded) when a tracing, profiling or monitoring tool is active, a
method descriptor's receiver fails its check, or an argument is not of its declared kind;
otherwise it runs the boxed body. `ERR` (`THROWS`) takes the raise exit; the result goes to
the destination, then the tier's allowed byte is checked unless the leaf is pure or
read-only. A `CALL_NATIVE` of a method descriptor takes this path too: the helper checks the
receiver.

### 6.4 Leaf calls and native special methods (ADR 0223)

**Leaves** (`MethodDef::as_leaf(effects)`, `record/calls/declared.rs`). A definition declared
a leaf states that its boxed body runs no Python (no argument conversion protocol, no
callback), inspects no frame and keeps the GIL, with at most the `SigEffects` given; with
`CALLBACKS` (a method of a `#[native(py, open)]` class, which reads attributes through the
protocol) or `YIELDS` it may run Python or release the GIL, and is called only at inline
depth 0 with every cell published, never from the slot paths below, the pc and base
published but not the dirty slots (as `helpers::call` does for any Python-running helper).
It gets one call-table row on first use
(`helpers::typed::leaf`, keyed apart from its sig row): `trace_leaf(th, def, receiver, count,
a0, a1)`, which runs `descr::call_def` on the boxed body, its effects mapped as a sig's
(§6.3), its result `val` (`ERR` with the exception pending). At `CALL`/`CALL_METHOD` after
every other recorded shape declined (typed path, intrinsics, inline bodies, fusion
producers), right before the generic call, a native function or method descriptor whose
definition is a leaf and
takes the call's arity (`descr::def_takes`; at most 2 values after the receiver) is recorded
as: the callee's identity and definition-word guards; a method descriptor's receiver type
(`hdr.type` of an `obj`) unless the definition accepts any receiver; the receiver (a
builtin's bound `self` as a constant) and the values boxed; the call; `ERRCHK` when it may
raise. Nothing declines, so there is no `MISSING` guard: a leaf call is not a generic step and
does not count toward `mostly fallback`.
A declaration may restrict the arguments for which the body is a leaf
(`MethodDef::as_leaf_when(effects, &[LeafArg])`): an immediate `int` in a range (the
recorder converts it with `CONV int→i64` and guards `GE`/`LE` on bounds narrower than an
immediate's), an `int` or `float`, an exact `str` (its tag), an exact `bytes` (`hdr.type`,
and `FLOAD bytes.len` guarded `LE` the bound when one is declared), an exact `str` or `bytes`
(the recorded one), or anything. A call passing more arguments than the list names, or an
argument of another kind at recording, keeps the generic call; the slot paths below take
only leaves without argument kinds.
A wrong declaration is a miscompile: an undeclared write is reordered past loads, an
undeclared allocation collects without the pc published.

**Native slots.** `len()` and truth of an object of an immutable type (`calls::native_len`),
and `x[k]` (`access::get_item`) of an object whose type slot is a native method descriptor,
call the slot's typed entry when it takes the receiver and the key as `Value`s
(`typed::takes_values`), else its leaf body, else its trace body (int keys only), after the
receiver's type guard and the slot's definition-word guard. A boxed `__len__` result is
unboxed to `int` under its guard.

**Native special methods.** At a binary, in-place or value-producing comparison instruction
with an instance operand whose first protocol step is not a Python method, the recorder asks
`vm::dunder::native_operator_step` for the interpreter's first step that can act: the
subclass-first reflected call, the in-place method, the forward call, then the reflected call
(`number::operand_call`, `compare::compare_call`), passing over steps of an exact `bool`,
`int`, `float` or `complex` receiver whose other operand is no `int`/`float`/`complex`
instance (they return `NotImplemented` at once). When that step is a method descriptor or
slot wrapper whose definition has a typed entry over two `Value`s (`CALLBACKS` only at inline
depth 0) or a leaf body taking one argument, it guards both instance operands' type versions
(which fix the step and its slot), the slot's definition word, and calls it with the step's
receiver and argument in the step's order. A `Value` result is then guarded `NE
NotImplemented` behind a declined snapshot before the instruction: the exit re-runs the
instruction in the interpreter, which runs the protocol from the start (the reflected method,
the fallback or the `TypeError`), and no side trace grows there (`site_allows_native`). A
typed special method must therefore return `NotImplemented` before any effect; its typed
entry receives exactly the boxed body's two values.

## 7. Backend interface

### 7.1 Registers

Register numbers (the IR's `r` byte, `ExitState` indices, the assembler core): `0..=31` GPRs,
`32..=63` FPRs. arm64: `x0..x30` = 0..30, 31 = SP/ZR (never allocated), `d0..d31` = 32..63.
x86-64: hardware numbers `rax 0, rcx 1, rdx 2, rbx 3, rsp 4, rbp 5, rsi 6, rdi 7, r8..r15
8..15`, `xmm0..xmm15` = 32..47. A register set is a `u64` with bit `n` for register `n`; each
`target::<isa>` module exports its sets and register constants in this numbering (its encoder
may use its own typed register names, e.g. `emit::x64::{Gpr, Xmm}`).

| | arm64 (`target::arm64`) | x86-64 (`target::x64`) |
|---|---|---|
| pinned in traces | BASE x19, TH x20 | BASE rbx, TH r12 |
| reserved (never value registers) | x16, x17 (exit-stub and helper-call scratch), x18 (Darwin), x19, x20, x29 (fp), x30 (lr), sp | rsp (spill base; the trace never addresses through `rbp`), rbx, r12, r11 (helper-call and emitter scratch), xmm15 (FP scratch) |
| allocatable GPR | x0–x15, x21–x28 (24) | rax rcx rdx rbp rsi rdi r8 r9 r10 r13 r14 r15 (12; fast exit blocks and side-trace heads take a register no restored location names, `exit_scratch`, for object addresses) |
| allocatable FPR | d0–d31 | xmm0–xmm14 |
| caller-saved (clobbered by calls) | x0–x17, lr, d0–d7, d16–d31 (d8–d15 keep their low 64 bits) | rax rcx rdx rsi rdi r8–r11, all xmm |
| C arguments | x0–x7, d0–d7 | rdi rsi rdx rcx r8 r9, xmm0–7 |
| result | x0 / d0 | rax / xmm0 |
| helper call | `movz/movk x17` ×4 + `blr x17` | `call rel32` in reach (Linux maps the mcode area within 2 GiB of x2's text when it can), else `mov r11, imm64` + `call r11` |
| interpreter handler ABI (`J*` handler side) | pc x20, base x21, kbase x22, dispatch x23, th x24, ins w25 | pc r12, base r13, kbase r14, dispatch r15, th rdi, ins esi |

TH is the stable ABI thread of this activation, not a shared interpreter. Its poll word and
cached limit remain TH-relative on both targets.

### 7.2 Code emission

Assembly runs backwards (LuaJIT): each encoder writes into a byte buffer whose position
**decreases**; emitting an instruction places it immediately below the current position, which
then points at it (= the next instruction in execution order); already emitted code can be
re-patched by offset; running out of space is an error value, never a panic. Encoders are pure
code generation with no IR dependency and build on every host: arm64 instruction words
(`u32`), x86-64 instructions of at most 15 bytes; branch encoders take a byte displacement
relative to the branch and report when it does not fit; patch helpers rewrite a branch's
displacement in place. Type and method names are each encoder's (`emit::arm64`;
`emit::x64::Emitter`). x86-64: `Emitter::new(buf, origin)` knows the address
`buf[0]` executes at; branch encoders take an absolute target (displacement = target − (origin +
position after the instruction)); passing origin 0 makes buffer offsets the targets; an
out-of-range branch is `EmitError::OutOfRange`, a full buffer is sticky and reported by
`finish()` as `EmitError::Full`. `target::x64` exports `BASE TH TMP (r11) FP_TMP (xmm15) RESERVED
ALLOCATABLE_GPRS ALLOCATABLE_FPRS ALLOCATABLE CALLER_SAVED CALLEE_SAVED SCRATCH ARG_GPRS ARG_FPRS
RET_GPR RET_FPR` (sets as `RegSet(pub u64)` in §7.1 numbering), the §7.3 constants and
`EXIT_STUB_BYTES = 10`.

### 7.3 `ExitState` (`exit::ExitState`; same shape on both ISAs)

```rust
#[repr(C, align(16))] pub struct ExitState { pub gpr: [u64; 32], pub fpr: [u64; 32] }
```

| Field | Offset | arm64 | x86-64 |
|---|---:|---|---|
| `gpr[i]` | `8*i` | `x_i` for i in 0..=30 (x16, x17, x30 are stub scratch, not trace values); `gpr[31]` = trace sp at the exit | hardware number `i` in 0..=15; `gpr[4]` = trace rsp at the exit (before the stub's pushes); 16..31 unused |
| `fpr[i]` | `256 + 8*i` | `d_i` bits | `xmm_i` low 64 bits; 16..31 unused |
| size | 512 | | |

The spill base is the trace's sp at the exit (`gpr[31]` on arm64, `gpr[4]` on x86-64): spill slot
`i` is the word at `base + 8*i`. Each target module exports `EXIT_GPR_OFFSET = 0`,
`EXIT_FPR_OFFSET = 256`, `EXIT_STATE_SIZE = 512`, `SPILL_SLOT_BYTES = 8`, `SP_INDEX` (31 / 4).
The IR's spill slot `s` (1..=511) names slot `s`; slot 0 belongs to the exit stubs (arm64
`str lr, [sp]`).

### 7.4 Exit stubs (per trace, after the trace's code)

- **arm64** (LuaJIT's layout, lj_asm_arm64.h:51-77): `common: str lr, [sp]` then `bl
  x2_jit_exit_handler` (or, out of range, `ldr x17, lit; blr x17`), then two data words
  `trace_id: u32`, `nexits: u32`, then stub `k` = `bl common` for k = 0..nexits, then (far form) the
  8-byte-aligned literal. A guard for exit `k` branches to stub `k`. On entry to the handler:
  lr = address of `trace_id`; `[sp]` = address of stub `k` + 4, so `k = ([sp] - (lr + 12)) / 4`;
  every register except x16, x17, x30 holds the trace's value.
- **x86-64**: stub `k` = `push imm32 k` (`68 id32`) + `jmp rel32 common` (10 bytes each);
  `common: push imm32 trace_id; jmp x2_jit_exit_handler` (`jmp rel32`, or `jmp [rip+lit]` with an
  8-byte literal). On entry to the handler: `[rsp] = trace_id`, `[rsp+8] = k`, `rsp + 16` = trace
  rsp at the guard; every register holds the trace's value.
- The handler (`entry/*`) fills `ExitState`, calls `x2_jit_exit(th, &state, trace_id, k)`
  with th from the pinned TH register. `ExitResult` holds the exit word and an optional
  guarded machine-code entry. The handler returns the word from the `x2_jit_enter` frame
  (found at spill base + `entry::SPILL_BYTES`, §7.5) when the entry pointer is null. Otherwise it removes
  only the saved exit state and stub words and jumps to the entry in the existing native frame.
  Side-trace patching retargets the guard branch (arm64 `b.cond`/`cbz`/`tbz` if in range, else
  the stub's `bl`; x86-64 `jcc rel32`).

### 7.5 Entry

`x2_jit_enter(th, base, mcode, kbase) -> u64` (C ABI): saves the callee-saved
registers, sets BASE/TH and enters
`mcode` with sp (rsp) 16-byte aligned pointing at slot 0 of a per-entry spill area of 512
`u64` slots (`entry::SPILL_SLOTS`) (spill slot `i` = `[sp + 8*i]`); the argument registers still hold
`(th, base, mcode, kbase)`. The `x2_jit_enter` frame starts exactly 512 × 8 = 4096 bytes above
the spill base, so the exit handler finds it by sp arithmetic (nested entries through `CALLG`
need no saved-sp stack). The trace's sp at every exit stub equals its sp at entry; the trace
never moves sp outside a call sequence and never returns:
every way out is an exit stub or a link. Exit `k` of a trace maps to snapshot `k`; the
assembler turns IR snapshots plus the final register allocation into the runtime form
`trace::ExitSnapshot { pc, frames: Vec<FrameRecord>, entries: Vec<RestoreEntry> }` that
`x2_jit_exit` consumes (`RestoreEntry { slot, ty: BoxType, loc: Gpr|Fpr|Spill|Const }`,
`FrameRecord { base_slot, function, ret_pc, info }`, one per §5.2 frame marker).

### 7.6 The assembler core and the `asm::Backend` trait

`asm::assemble(ir, backend, Input { calls, code_addr, parent, link }) -> Result<(Assembled,
B), AsmError>` runs LuaJIT's backward pass (`lj_asm_trace`): `Backend::setup` (exit stubs: one
per snapshot plus the *step exit* number `nsnap`; room for the loop branch), for a trace without
`LOOP` `Backend::tail_exit(nsnap - 1)` or, with `link: Some(entry)`, `Backend::tail_link` (write
the last snapshot's `snapshot_stores` into the frame, then branch to the linked trace), then every instruction from the last to `FIRST`:
crossing a snapshot boundary moves to the previous snapshot, an instruction without uses and
side effects is skipped, a guard first allocates its snapshot's values (registers marked weak,
or spill slots), then `LOOP`/`PHI`/`USE`/`NOP`/`CARG` are the core's and everything else is
`Backend::ins`. At the head constants still in registers are rematerialised, `Backend::head`
runs (a side trace stores its parent exit's values) and PHIs spilled before the loop get
`RENAME`s. `Assembled { start, loop_start, snapshots: Vec<trace::ExitSnapshot>, roots }`;
registers and spill slots are in the IR (`assembled = true`), `RENAME`s appended after the
trace's instructions. Exit locations follow §5.3 (rename, else spill, else register); a
snapshot covering an `ERRCHK` has exit kind `Raise`, a `SNAP_SYNC` one `Sync`. A snapshot no exit leaves through (it covers no assembled guard and is not the tail of a trace without `LOOP`) is never allocated, so its runtime snapshot carries no value entries. Errors
(`AsmError`): `McodeFull`, `SpillOverflow`, `SpillOverlap`, `BranchRange`, `Unsupported(op)`,
`PhiTooComplex`, `BadIr`, `BadAllocation`; `reason()` gives the abort text.

The allocator is LuaJIT's `ra_*` on `Asm`: `alloc1`/`alloc_ref` (hint, unmodified register for
invariants, callee-saved otherwise, else `evict` of the lowest ref, preferring weak ones), `dest`
/`dest_reg` (frees the definition's register, stores a spilled value after it), `left`
(`ra_leftov`), `scratch`, `pick`, `evict_set` (calls), `spill_slot`, `rename` (+`RENAME`);
constants are never spilled, only reloaded. Helper calls: `Asm::asm_call(r, publish)` evicts the
scratch registers, places the result (`RET`/`FPRET`), calls `Backend::call`, then the arguments
(`call_arguments`: `Thread` from TH, `F64` in FP registers, `Val` arguments boxed with
`Backend::box_to`, the rest raw) and finally `publish` for helpers that may allocate or raise.
`Asm::snapshot_stores(snapno)` lists the `(slot, ref)` pairs `CALLG` writes back.

```rust
pub trait Backend: Sized {
    const GPR: RegSet; const FPR: RegSet; const SCRATCH: RegSet;   // allocatable / call-clobbered
    const BASE: Reg; const TH: Reg; const RET: Reg; const FPRET: Reg;
    const ARG_GPR: &'static [Reg]; const ARG_FPR: &'static [Reg];
    fn pos(&self) -> usize;                 // buffer offset of the last emitted code
    fn near_limit(&self) -> bool;           // red zone reached or buffer full
    fn setup(cx: &mut Asm<'_, Self>, nexits: u32) -> Result<(), AsmError>;
    fn ins(cx: &mut Asm<'_, Self>, r: IrRef) -> Result<(), AsmError>; // guards exit via cx.snapno
    fn mov(cx: &mut Asm<'_, Self>, dst: Reg, src: Reg);
    fn remat(cx: &mut Asm<'_, Self>, dst: Reg, k: IrRef);            // constant k into dst
    fn spill_load(cx: &mut Asm<'_, Self>, dst: Reg, slot: u8);
    fn spill_store(cx: &mut Asm<'_, Self>, src: Reg, slot: u8);
    fn spill_copy(cx: &mut Asm<'_, Self>, to: u8, from: u8);
    fn call(cx: &mut Asm<'_, Self>, addr: usize) -> Result<(), AsmError>;
    fn box_to(cx: &mut Asm<'_, Self>, dst: Reg, r: IrRef) -> Result<(), AsmError>;
    fn jump(cx: &mut Asm<'_, Self>, target: usize) -> Result<(), AsmError>;
    fn loop_fixup(cx: &mut Asm<'_, Self>) -> Result<(), AsmError>; // back branch -> current pos
    fn tail_exit(cx: &mut Asm<'_, Self>, exitno: u32) -> Result<(), AsmError>;
    fn tail_link(cx: &mut Asm<'_, Self>, snapno: u32, target: u64) -> Result<(), AsmError>;
    fn head(cx: &mut Asm<'_, Self>) -> Result<(), AsmError>;
    fn defers_snapshot(cx: &Asm<'_, Self>, r: IrRef) -> bool { false } // ins calls snap_prep
}
```

A stack `PHI` uses separate spill slots for the current (left) and next (right) values:
a body exit can still need the current value after the next has been computed. On the back
edge, before the register shuffle, every stack `PHI` copies its next value to the current
slot and refreshes the current register if one is live. This includes `PHI`s separated by
`NOP`s left by narrowing. The pre-roll establishes the current values and skips these copies.

A value on a loop-carried chain (computed in the body from a `PHI`'s left value and feeding
the same `PHI`'s right value, such as `t1 = q1 + t0`, `t2 = q2 + t1` of a strip-unrolled sum;
`Asm::carried`) takes the destination register of the operation that reads it when the other
operand is not on such a chain: arm64 allocates it first with the destination as hint (its
three-operand instructions keep the operand order), x86-64 swaps the operands of a commutative
`ADD`/`MUL` (`swap_ops`, as for a constant). The whole chain then lives in the `PHI`'s register
and the `LOOP` shuffle moves nothing on the sum's dependency chain.

arm64 defers the snapshot of `ADDOV`/`SUBOV` whose snapshot no later guard has allocated: the
result may then take the register of an operand that dies there but the snapshot restores (a
loop-carried value updated in place, so the `LOOP` shuffle needs no moves); the overflow branch
goes to an *undo island* entry (two words reserved per such instruction between the loop branch
and the stub block) that recomputes the operand and branches to the stub. x86-64 does the same
(`int_arith_undoable`): twelve bytes per such instruction between the loop branch and the stub
block, filled with `int3` and written when the instruction is assembled (`Emitter::emit_at`):
`sub`/`add` of the other operand or immediate, then `jmp rel32` to the stub; only when the
operand shares the result's register (otherwise `mov dst, a` keeps it). A `SINK` entry
restores as `Loc::Sunk(i)` with `ExitSnapshot::sunk[i]` built from `ir::sunk::sunk_object`
(stores of raw IR type keep `ty: None`); `CALLG` with a `SINK` entry and a side trace of an exit
with one abort with `BadIr`.

Every method emits backwards. ISA entry points: `asm::arm64::assemble_into(ir, buffer, origin,
trace_id, input) -> Result<(Assembled, exit_stubs_offset), AsmError>` (code ends at the buffer's
end; `exit_stubs_offset` = stub 0 from the trace's first byte, `trace::Placed::exit_stubs`) and
`asm::arm64::patch_exit(code, origin, stubs, exitno, target) -> Result<Vec<(offset, word)>, _>`
(every branch to stub `exitno` that reaches `target`, plus the stub as `b target`). `CALLG`:
write back `snapshot_stores`, `th.pc = code_addr + 4*k`, `th.base = BASE`, call
`x2_jit_step(th, pc, base)`, leave through the step exit unless it returned `STEP_EXIT`; the
engine returns `x0`/`rax` of a step exit unchanged. `OBAR`: `ldrb [owner + hdr.gc]`, skip
unless bit 0 (`WATCH`), call the `barrier` helper (call id 1; `step` is call id 0); both
backends save and restore the call-clobbered registers in use around the call on that cold path
(below `sp`/`rsp`, 16-byte aligned) instead of evicting them. `ABAR` uses the same `WATCH` test, followed by a heap-tag test for
a dynamic boxed value, and passes the physical index to the cold helper. A card does not
cover an arbitrary subsequent write to the same owner ([gc.md §(b)](gc.md#b-the-write-barrier-gcflagswatch)).

Collecting calls (`CALLA`/`CALLS`, `CALLG`, the allocation of an unsunk `NEWTUPLE`/`NEWLIST`/
`NEWOBJ`): the backends evict every call-clobbered register before the call, so a GC reference
live across it is in a callee-saved register or a spill slot of the trace's frame. The collector
is non-moving and scans the native stack and callee-saved registers conservatively, interior
pointers included (gc.md, "Native locals are roots"), so those references stay alive and valid
with no other bookkeeping. An unsunk allocation carries `GUARD` and its own snapshot at its pc;
it calls `alloc_tuple(th, n)`, `alloc_list(th, n)` or `alloc_object(th, class address, slots)` (by name),
exits through that snapshot when the helper returns `MISSING` (no exception pending: the
interpreter re-executes the instruction and raises `MemoryError` itself), and yields the
object's address.

### 7.7 Trace ends and links (LuaJIT `LJ_TRLINK_*`)

A trace without `LOOP` ends as its `Input` says; the last snapshot is the state at the end.
It is observable even when no instruction follows it. Narrowing preserves the full width of
its values: a link writes the refs directly, without going through exit boxing.
Without `link`/`uprec` it is the tail exit through that snapshot (LuaJIT
`LJ_TRLINK_INTERP`/`RETURN`); fast exits (`fast_exits`) apply when its resume pc is not the
trace's own anchor, which covers the `RETURN` of an entry trace. The backends emit (program
order):

- **`Input::link: Some(entry)`** (`LJ_TRLINK_ROOT`, `Backend::tail_link`): the snapshot is at
  depth 0. A same-frame link first checks for a pending poll (`POLL`), then writes the
  snapshot's value entries into their slots (boxed) and branches to `entry`
  (far: `ldr x17, lit; br x17` / `mov r11, imm64; jmp r11`). The `LinkPoll` exit restores
  the destination snapshot and services the poll before resuming at that guarded entry
  (jit.md §10.5). Side traces ending at an anchor with a trace, entry traces stopping at a
  loop header that has a trace.
- **`Input::uprec: Some(UpRecLink { extent, frames })`** (`LJ_TRLINK_UPREC`,
  `Backend::tail_uprec`; Python has no tail calls: `return f(x)` is up-recursion too): the
  snapshot is at word 1 of the root function inside an inlined self-call (recorder: every
  frame marker, each frame's changed live slots, the new frame's parameters and `UNBOUND`
  locals). `extent`/`frames` are the recording's `Finished::max_top`/`max_frames`. With `d`
  frames and the innermost base slot `b`, `B' = BASE + 8*b`:
  1. guards (exits through the snapshot, a `Guard` exit with frames that `exit::restore`
     rebuilds; the interpreter makes the call and raises itself): `B' + 8*extent <=
     th.stack_end` and `th.depth + d + frames <= th.recursion_limit` (unsigned);
  2. every value entry (boxed, relative to `BASE`) and each frame's four header words as
     `exit::restore` writes them: `caller_base` = the raw address of the caller's base (the
     root's is `BASE`), `ret` = the code address of `ret_pc` in the caller's code | the frame
     kind (`Cont` for `FRAME_CONT`), `func`, `info` (all but `caller_base` are constants);
  3. `th.depth += d`, `th.high_water = max(th.high_water, BASE + 8*top)`;
  4. `BASE = B'`, then a branch to the trace's own start (each backend patches it to
     `Assembled.start` in its `assemble_into`).
- **DownRec** (`LJ_TRLINK_DOWNREC`, not emitted yet): the trace starts at the
  `RETURN` of a function trace's root frame and returns into the caller's continuation, a
  frame of the same function. The recorder guards the caller's header (`func`, `ret` via
  `XLOAD` of `BASE - 16`/`BASE - 24`) and the frame-size guard `caller_base == BASE - 8*k`;
  the link writes the snapshot relative to `BASE - 8*k`, `th.depth -= 1`, `BASE -= 8*k` and
  branches to the trace's own start.
- **GenCall** (`Link::GenCall(id)`): a recursive generator call (`yield from f(...)`,
  nqueens `solutions`). The trace ends after a `gen_push` (§6.1 row 72; guarded `NE 0`, so
  the frame exists). The tail:
  1. writes the last snapshot into the caller frame (relative to the old `BASE`), like
     `tail_link`;
  2. sets `BASE := th.base` (the new generator frame's base that `gen_push` published);
  3. branches to trace `id`, the generator body's trace, whose room `gen_push` checked
     (`packed` room).

  The last snapshot holds no `SINK`, `i64` or deferred-store entries (§5.6, §2.1, §5.10).

## 8. Text format (`ir::dump::dump`, `ir::parse::parse`)

```text
trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
k K006 flt KFLT 0x3ff0000000000000
k K008 u32 K32 7
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > + int ADDOV 0002 K004
snap 1 ins 0004 pc 5 top 9 depth 1 flags 0 count 0 mcofs 0 [ 1:0003 2:0002! F4:K010/2/12/0/1 4:K001 ]
0004 > nil LOOP
0005 nil CALLS 0003 call:flt_mod
0006 int PHI 0003 0007
```

- Header `trace ID start PC`, plus ` asm` after assembly and ` sink` after sinking (in that order). Blank lines and lines starting with
  `#` are ignored.
- One line per constant, from `K001` down (`k Knnn [>] [+] [*] type OP [payload] [@r/s]`):
  `KINT`/`KI64` signed decimal, `K32` decimal (signed for `i32`), others `0x` hex. Payload slots
  are not printed (a two-slot constant uses two numbers: `K004`, then `K006`).
- One line per instruction (`nnnn [>] [+] [*] type OP operands [@r/s]`): `>` GUARD, `+` PHI,
  `*` MARK; operands by mode: refs `nnnn` / `Knnn` / `-` (0), literals `#n` / `#0xn`, field names
  (`list.len`), `CONV` modes `src.dst` (`int.flt`), `FPMATH` names (`floor ceil trunc sqrt f32`),
  calls by helper name (`call:flt_mod`; a typed native entry `call:N:name`, §6.3; `parse` also
  reads an id, `call:N`); `@r/s` (decimal register byte and spill byte) on every slot in register
  mode.
- `snap N ins nnnn pc P top T depth D flags F count C mcofs M [ entries ]` before the first
  instruction it covers (after the last instruction when it covers none); entries `slot:ref` with
  `!` NORESTORE and `~` SINK suffixes, frame markers `Fslot:fref/ret_dst/resume/flags/nargs`.
- Instruction numbers are decimal. `parse(&dump(&t)) == t` for every trace before assembly; after
  assembly the dump round-trips (`dump(&parse(&text)) == text`).

## 9. The `ir` module API

| Item | What |
|---|---|
| `IrBuf::new(id, start_pc, parent, exitno)` | fixed constants and `BASE`/`TH` |
| `emit(op, t, op1, op2)`, `cse(op, t, op1, op2)` | append; append unless an identical instruction exists after both operands (the caller decides when CSE is valid) |
| `kint kflt kobj kptr kval ki64 k32`, `IrBuf::kpri(t)`, `IrBuf::kbool(b)` | interned constants (`kflt` canonicalises) |
| `ins get ins_mut op ty payload nins nk chain inst_refs const_refs rollback` | slot access, the two ends, iteration, undo to a ref |
| `const_raw(r)`, `const_bits(r)` | a constant's register contents / boxed `Value` bits |
| `snapshot(pc, topslot, depth, flags, &[SnapEntry])` | add (merging with a previous snapshot that covers no instruction yet); `push_snapshot`, `snaps`, `snap_entries(_mut)`, `snap_mut`, `snapshot_at(r)`, `regsp(snapno, r)` |
| `types::{box_bits, unbox_bits, canonical_f64, int_raw, int_payload}` | §2 conversions |
| `verify::verify(&buf, Option<&[CallInfo]>) -> Result<(), VerifyError>` | SSA order, operand modes, type rules, guards covered by snapshots, constants, snapshots, calls against the table |
| `verify::verify_flt_uses(&buf, Option<&[CallInfo]>)` | every use of a `flt` has a NaN payload rule (debug builds, before assembly; §2) |
| `nan::{Payloads, uses, FltUse}` | the `flt`s that may hold a NaN payload, and how each instruction treats a `flt`'s bits (§2) |
| `interp::run(&buf, &mut dyn Env, &Config) -> Result<Outcome, InterpError>` | the reference interpreter: `Env` supplies memory (`load`/`store` by `Width`), `alloc`, `call`, `step` (`CALLG`), `barrier`; `Config { base, th, max_iterations }`; `Outcome::Exit(Exit { kind: Guard/Raise/End, snapno, at, pc, sync, slots, frames, iterations })` or `Outcome::Limit`. PHIs take their second operand's value at the back edge, all at once; a trace without `LOOP` leaves through the snapshot in effect at its end. |
| `for_each_irop!`, `IrOp::{info, from_u8, from_name, negate_int, negate_flt, swapped, store_of}`, `Field`, `ops::{SLOAD_*, XLOAD_*, FPM_*, conv_mode, conv_guard}` | the tables |
| `nop(r)`, `rebuild_chains()` | replace an instruction by `NOP` unlinking it; recompute instruction chains after in-place rewrites |
| `sunk::{is_alloc, store_target, sunk_object, sunk_objects}` | §5.6 |

## 10. On-the-fly optimisation (`opt::Opt`, `opt::fold`)

The recorder emits every instruction through `Opt::emit(&mut buf, op, t, op1, op2) ->
Result<Folded, IrError>` (`emit_ins` takes an `IrIns`), one `Opt` per trace being recorded.
Constants are never emitted this way: they come from `buf.kint` etc.

| Item | What |
|---|---|
| `Folded::Ref(r)` | the value: a new instruction, an earlier identical one (CSE) or a constant |
| `Folded::Drop` | only for nil-typed instructions: a guard that always holds, a redundant `ABC`, an `OBAR` that is not needed, a guard CSE'd to an earlier identical one |
| `Folded::Fail(r)` | a guard that can never hold (constant overflow, constant false compare, impossible `UNBOX`, zero divisor), appended as is at `r`; `Opt::failed()` keeps the first. LuaJIT aborts the recording here (`LJ_TRERR_GFAIL`) |
| `OptFlags` | `FOLD CSE ABC FWD DSE` (`ALL` default, `NONE`): `Opt::with_flags`, `set_flags` |
| `MemOpt` trait (`opt/mem.rs`), `Opt::set_mem` | `load(&mut buf, ins) -> Result<Option<IrRef>, IrError>` (forwarding of `FLOAD ALOAD ILOAD XLOAD CALLL`, under `FWD`), `store(&mut buf, ins) -> Result<StoreAction, IrError>` (`Emit`/`Drop`, under `DSE`) |

FOLD (`opt/fold.rs`, LuaJIT `lj_opt_fold.c`) is a table of `(op, left-op, right-op) => handler`
rows, tried from `(op, l, r)` to `(op, any, any)`. It does the following:

- Constant folding with the reference interpreter's semantics (§3.3).
- Python-valid algebra:
  - ints: `x+0`, `x*1`, `x*0`, `x*-1 → NEG`, `x*2 → x+x`, `x-x`, `x//1`, `x//-1 → NEG`, `x%±1`, `x-k → x+(-k)`;
  - `//` and `%` by a positive power of two become a shift and a mask. Other positive constants
    use a precomputed reciprocal and `UMULH`. A dominating nonnegative guard removes the
    sign adjustments. For a negative dividend, the quotient of its
    bitwise complement is complemented to round down. `//` and `%` share the quotient through
    CSE; the remainder is `x - q*d`.
  - floats: `x*1.0`, `x*2.0 → x+x`, `x-0.0`, `x+-0.0`, `x/2^k → x*2^-k`, `x-k → x+(-k)`; never `x+0.0` or `x-x`;
  - bit and shift identities, double `NEG`/`BNOT`, `ABS` of `NEG`/`ABS`.
- Reassociation of wrapping raw `ADD` and of the bit operations and raw shifts with constants (never across an overflow check).
- `i64` `x - (y + k)` becomes `(x - y) + -k` when CSE finds `x - y` (`sub_offset`): the copies
  of an unrolled loop index from one counter, `last - (i + 1)` beside `last - i`.
- `CONV` chains.
- Compare canonicalisation: lower ref on the right, `op ^ 3` swap; `x op x` folded for non-floats and non-NaN floats; float compares of two `CONV int→flt` become int compares.
- A float `UGE x k` with a constant `k <= 0` (the `math.sqrt` domain guard, which lets NaN through) is dropped when `x` is `>= 0` or NaN by its definition: a constant, `MUL y y`, `ABS`, `FPMATH sqrt`, or a `MUL`/`ADD`/`MAX` of two such values (not `DIV`: `y / -0.0` is `-inf`).
- `BOX`/`UNBOX` pairs, identity compares of boxed values, and `UNBOX` against an earlier `UNBOX` of the same value (reuse, or `Fail` when the types are disjoint).
- A signed constant bound on an SSA value is dropped when an earlier guard in the same trace
  section establishes an equal or tighter bound. The earlier guard and its exit stay in place.
- Distinct `NEWLIST` references defined in the current trace section cannot denote the same
  object. The identity guard folds without looking through loop-carried refs; either allocation
  can then sink if it has no other escaping uses.
- Zero tests (`EQ`/`NE` against an integer 0): `MIN(v, c)` with a constant `c >= 1` tests `v`
  (below 0 the minimum is `v`, from 1 on at least 1), `a ^ b` tests `a == b`. A Latin-1 table
  char compared with a one-character constant, `MIN(unit ^ point, 1)` in a loop body, becomes
  `unit != point`.
- `ABC` elimination:
  - constants;
  - a smaller constant index under an earlier larger one on the same length (LuaJIT's widening of the earlier check is not done: it would move the exit);
  - `abc_fwd`;
  - loop-invariant checks after `LOOP`.
- `OBAR` on a fresh `NEW*` with no allocation, call or `LOOP` since is dropped.

Rules that look through an operand respect the `PHI` flag (PHI barrier). Address instructions (`AREF FREF IREF`) are never folded into another instruction, because `ALOAD`/`ASTORE`/`ILOAD`/`ISTORE` and the memory optimiser key on them. CSE still merges identical ones. A CSE hit returns `Drop` only for guards and `OBAR`; a nil-typed `CARG` returns the earlier cell.

CSE matches opcode, both operands and base type above both operands and a floor:

| Instruction | Floor (CSE stops at the latest of these) | Never CSE'd |
|---|---|---|
| loads | `*STORE NEW* CALLA CALLS CALLG` | — |
| readonly fields | `NEW* CALLA CALLS CALLG` (not the stores) | — |
| `XLOAD_READONLY` loads | same as readonly fields | — |
| `XLOAD_GUEST` loads | forwarded up to `CALLG` or a `CALLS` whose helper runs Python | — |
| `SLOAD` | `CALLG CALLS` | — |
| `OBAR` | `NEW* CALLA CALLS CALLG LOOP` | — |
| `CARG` | `LOOP` | — |
| `POLL`, `th.poll`, `XLOAD_VOLATILE` | — | always |

Stores, allocations, `CALLA`/`CALLS`/`CALLG` and structural instructions are always appended.

## 11. Optimisation passes over the IR (`jit::opt`)

| Pass | Entry point | Order and contract |
|---|---|---|
| FOLD/CSE | `opt::Opt::emit` | on every emitted instruction; calls the `MemOpt` hook for loads and stores |
| memory (`opt::mem`, LuaJIT `lj_opt_mem.c`) | `Mem::new(calls)` installed with `Opt::set_mem`; `forward_load`, `eliminate_store`, `alias`, `obj_alias`, `barrier_needed` | store-to-load forwarding and redundant-load elimination (a stored `BOX x` read through the typed view is `x`, a stored `UNBOX y` read boxed is `y`, unless the stored value carries the `PHI` flag; otherwise it appends a `BOX`/`UNBOX` between the views; in loop optimisation the pre-roll `x` then becomes a typed loop-carried `PHI`), dead-store elimination; stateless (each call scans the IR backwards), never rewrites a store below `LOOP`; off in register mode. A store that only may write the loaded location does not end the search when the store found before it does write the location and both wrote the same value (two generators of one function suspended at the same `YIELD`). A store of the value an earlier store wrote is dropped across a `CALLS` of a `STORE_DICT` helper when its memory is no dict memory (a generator's resume state across `dict_set`). Kill rules: aliasing stores (two objects a guard `NE a b` before the access proved different never alias, `alias_at`, §11.1; raw memory of a known region, a frame slot at `BASE` plus a constant or a summing sink's native state, never aliases a field, an inline value, an item of a known heap array or the other region, §11.1; a dict's storage buffer, a raw address derived from `FLOAD d dict.entries` or `dict.indices` by `AREF` or `ADD` at any offset as the inline `del d[k]` writes its tombstone and hash word, is such a region too, except that the items of dict entries live in it, and it counts as dict memory for `STORE_DICT`); `CALLS`/`CALLG` kill mutable memory and version fields; `CALLN`/`CALLL`/`CALLA`/allocations kill only the thread's fields; immutable tuple fields and items, `rangeit.step`, `method.func`/`method.self` and `gen.func` live forever; tuple items, list items, generator image slots and dict entries never alias each other; `th.poll`, `hdr.gc`, volatile `XLOAD`s are never forwarded. Barrier elimination: FOLD drops an `OBAR obj` when `barrier_needed` is false, i.e. no store since the last collection point (allocation, `CALLA`/`CALLS`/`CALLG`, `LOOP`) or the last `OBAR obj` may write a heap reference into `obj` (stored values of type `none`/bool/`int`/`flt`/raw scalar, or an immediate `KVAL`, never need one); barriers follow their stores. Indexed `ABAR` writes cover only their physical entries; they do not subsume whole-owner barriers. Neither the generational nor the incremental collector needs the overwritten value: logging the destination of a new heap edge suffices (gc.md §(b)–(c)) |
| DCE (`opt::dce`, LuaJIT `lj_opt_dce.c`) | `dce(&mut buf) -> usize` | first points plain snapshot entries holding `BOX x` of an `int`/`flt`/`bool` `x` (no `PHI` flag on either) at `x` (exits box typed entries; a box kept only for snapshots dies); marks snapshot values and operands of kept instructions; keeps guards, stores, calls with effects, `LOOP`/`PHI`; unused instructions become `NOP`, chains are rebuilt; run when the recorder closes a loop, before loop optimisation |
| loop optimisation | `opt::loop_` | after DCE; preheader guards after the pre-roll prove counted index checks and counter arithmetic (§11.5), typed-array views apart (§11.1), hoist invariant pointer base+offset additions, emit preheader `i64` initial counters for counted loops, and coalesce same-index `ABC` guards over distinct invariant lengths within an effect-free segment via a preheader `MIN`. A range proof for one length covers only that length; the first remaining guard checks `ABC(min_len, idx)` and covers the others |
| narrowing (`opt::narrow`, after LuaJIT's induction-variable narrowing) | `narrow(&mut buf) -> usize` | after loop optimisation (and on side/return traces before pairing): `ADDOV`/`SUBOV`/`MULOV` on shifted `int` lose their overflow guard when result endpoints fit the payload range (`BAND`, nonnegative `BSHR`, `SLOAD_I32`, compare guards and induction bounds, §11.5). Counts and widens 1..=8-step counted `PHI int` chains (plain and strip-unrolled) to `PHI i64`, elides snapshot-only `PHI int`s, runs preheader endpoint predication (§11.6), folds the exact 4-step 32-bit SWAR Hamming-weight sequence (`x -= (x >>> 1) & 0x55555555; x = (x & 0x33333333) + ((x >>> 2) & 0x33333333); x = (x + (x >>> 4)) & 0x0f0f0f0f; imul(x, 0x01010101) >>> 24`) to `POPCNT(u32(x), 64)` when `target::popcnt()` holds, and runs fixed-point demanded-low-32-bit elision across `i64` PHIs and plain `Width::I32` snapshots (tagging affected snapshot entries `SnapEntry::I32` before replacing truncating/extending `CONV` pairs). Off in register mode |
| pairing (`opt::pair`) | `pair(&mut buf) -> usize` | after narrowing, before sinking (chain mode): two `FPMATH sqrt` or two `flt` `DIV` become one packed operation, across guards by replaying their snapshots where `ACROSS_GUARDS` (§5.12); rebuilds the buffer through `IrBuf::reorder` |
| sinking (`opt::sink`, LuaJIT `lj_opt_sink.c`) | `sink(&mut buf) -> usize` | after pairing, before assembly, when `opt::sink::ENABLED` (§5.6) |
| store deferral (`opt::defer`) | `defer_stores(&mut buf) -> usize` | after sinking, before assembly (§5.10) |

### 11.1 Alias rules and their proof obligations (`opt::mem`)

For a non-thread load, forwarding searches the suffix after the last scalar store, `LREV`,
`CALLS` or `CALLG` using only the load's opcode chain. Nothing else in that suffix can change
the location. At and before that boundary the full alias and call-effect checks still apply;
thread fields use those checks throughout, since even a non-storing call may publish them.

`opt::mem::alias_at(buf, a, b, at)` answers for the two locations as the instruction at `at`
sees them; `alias` is the same without position facts (`at = None`). A `No` lets a load at
`at` forward across the store, a store at `at` pass the store before it, and `opt::defer`
treat the instruction at `at` as not observing a pending store. Every `No` must hold for the
values the refs denote at `at` in every iteration in which `at` runs.

**Raw regions.** A `Raw` address is split into a base and a constant offset (`ADD base k`
with a `KI64` `k`; any other address is its own base at 0). Two addresses with one base are
disjoint when their bytes do not overlap and the same word when offset and width agree. A base
of known region never aliases a `Field`, an `Inline` value, an `Item` whose base has a known
owner (`FREF tuple.item0`, `FLOAD list.items`, `FREF gen.image`, `FLOAD dict.entries`,
`FLOAD dict.table`) or a base of the other region:

- *Frame*: `BASE` (frame header words and slots of the loop frame and of the frames inlined on
  top of it). The value stack is its own `mmap` (`vm::stack`), disjoint from the GC heap, from
  `abi::Thread` (the `th.*` fields) and from list and dict buffers. A generator's frame image
  is heap memory (a resume copies it onto the stack, `YIELD` copies it back), so a running
  generator's slots are frame slots and its image is an `Item`.
- *Sink*: the result of `FEED_FLOAT_SUM` or `FEED_INT_SUM`, the state of the `sum()` run
  feeding the trace (`SumState`), a local of that native frame on the machine stack: neither
  the heap nor the value stack.

- *Str bytes*: `FREF s str.data`, or `ADD (FREF s str.data) x` for any `x` (a byte index the
  trace checked against `str.length`): the inline bytes of a str, inside the object after
  its fixed fields. They overlap no field but `str.data` itself (their first byte, which the
  rule leaves `May`), no inline value, no item of a known array and no other region. Two str
  bases are one base only when they are the same `FREF` (different offsets then disjoint).
  Strs are immutable, so the only stores into these bytes build a fresh string.

- *Set tables*: `AREF (FLOAD s set.entries) i`, the raw view of a set's entry table (the inline
  `in` probe reads stored hashes through it): the set's own buffer, so no field, inline value,
  item of another known array or other region. An `Item` through the same table has no known
  owner and stays `May`.

- *Buffer bytes*: `FLOAD c backing.data` (or a `BUFFER_AT` slot) through `ADD`s and `AREF`s at
  any offsets: an `ArrayBuffer`'s bytes, outside the collected heap. Views of one buffer, and
  external cells over another's bytes, may overlap one another; raw memory of unknown region
  may overlap them, except a raw address inside a named heap object (`FREF` of a heap
  object's field, at any offset: a compact dict's literal storage, say). No `Item` lies in
  them, whatever its base: items are `Value`s, which buffer bytes never hold.

- *Native payloads*: `FREF k hdr.type` of a constant native object `k` (a brand table's slot
  count and slot pointer), at any offset: inside an object that holds no inline value and no
  item of a known array, so only a field (which may be the object's own) stays `May`. A brand
  table's insertion goes through a call that may store; a collection moves entries within the
  slots but never the slot count or pointer.

Any other raw base (`FLOAD th.base`, a loaded pointer, a pointer constant against a non-constant
address) may alias everything; an `Item` of an unknown base may alias any raw address.

**Detached dict tables.** `FLOAD d dict.table` is the base of an item array of its own kind,
owned by `d`: the detached dict's private buffer, which is no embedded table's entries and no
other known array, so items of the two dict kinds never alias. Its items are dict memory (a
`STORE_DICT` helper ends them, as it ends the `dict.table` load: a growth or a rebuild
replaces the buffer, and `ir::verify` rejects a pointer derived from it across such a call).
Two rules follow from where the pointer and its items sit:

- *One word, three names.* `dict.table` is the word that is `dict.used` on an embedded table
  and `dict.literal_owner` on a compact dict. A store through either of those names is `May`
  against `dict.table` of an object that may be the same one, and never `Must` (the stored
  word is not a table pointer to forward). Every other pair of different fields stays `No`.
- *Index origin.* An item of `dict.table` counts words from the table pointer; the same
  table reached through a raw load of its entries pointer (a JavaScript named access:
  `XLOAD` from `FREF d dict.literal_owner`, an array of unknown owner) counts from the
  first entry. An item of `dict.table` against an item of an unknown owner is therefore
  `May` whatever the two indices are. A raw store through such a loaded pointer has unknown
  region and may alias everything.

*Obligation (the recorder's; `access::detached_global_value`, the only reader, loads globals):*
an item of `dict.table` is loaded only where the dict's keys
version is checked (a guard, or a dependency that closes the trace's entry), with the entry
resolved at that version (`dict::detached_value_word`); a clear, a rebuild and a growth reset
the version, so the pointer is neither null nor stale there.

**Typed-array views apart (`opt::mem::views_apart`).** An element address is a view's first
element `ADD (FLOAD (FLOAD v jsta.cell) backing.data) (FLOAD v jsta.byte_offset)` plus `ADD`s
and `AREF`s (`mem::element_view`). Two elements of different view refs `a` and `b` are `No` at
`at` after a guard `GE (MAX first_a first_b) (MIN end_a end_b)` before `at`, where `first_v`
and `end_v` are `ADD (XLOAD (FLOAD v jsta.cell)) (FLOAD v jsta.byte_offset|byte_end)` in
`i64` (the cell's first word is `backing.data`), and no `CALLS` or `CALLG` lies anywhere after
the guard. Obligations:

- *In span.* The recorder adds to a view's first element only an index checked against
  `jsta.length` (`record::js::typed::element`, `byte_end <= backing.byte_len` checked too), so
  every element of `v` lies in `[first_v, end_v)`. Views of one buffer, overlapping buffers
  and one view under two refs fail the guard; only it, never ownership or the refs being
  two, tells views apart.
- *Shrink flag.* The `byte_end` check is per view only once the process has shrunk a buffer
  or the trace has called something. Before that, one guard that a process-wide byte
  (`js_runtime::buffers::bounds_shrunk_flag`) is still 0 covers every view: a view is made
  inside its buffer and only a detach, a transfer or a shrinking resize takes bytes away,
  each of which sets the byte for good. A loop root that calls reads the byte again at its
  header (`Recorder::recheck_dependencies`).
- *Stability.* A view's span moves only when its buffer is resized, transferred or detached,
  each a call; the trace reloads `backing.*` after one, and the rule ignores guards before it.
- *Back-edge.* The guard is not copied into the body. `opt::loop_` emits it after the pre-roll
  (under the loop snapshot) only for views the loop does not change (no `PHI`, body value the
  ref itself), so the body's copies of the stores it covers go through the checked views.
  It asks for it when the first copy of the body still loads an element at a pre-roll address
  and every pre-roll store that may write that element is an element store through another
  such view, with no `CALLS`, `CALLG` or `LREV` in the pre-roll; at most 4 pairs, then the body
  is copied again. If that copy fails, the loop is copied without the guards.
- *Speculation.* Nothing checks the spans at recording: views that do overlap leave at the
  loop header on every entry after the pre-roll, with exact state.

**Latin-1 table strs (`opt::mem::table_char`).** A str loaded as `ALOAD (AREF Ktable i)` typed
`str`, where `Ktable` is the runtime's table of one-character Latin-1 strs
(`IrBuf::note_char_table`, set by the recorder when it indexes the table), is the exact
one-unit compact str of code point `i`: `str.length` forwards to 1, `str.data` (its unit, `u8`)
to the byte `i` was converted from, and FOLD makes `BAND (CONV (FLOAD c str.state)) k` 0 when
`k` has only width and prefix bits (`6 | PREFIX_FLAG`). *Holds:* `string::init` fills the table
once at start-up with such strs and nothing replaces them; their length, width and unit
never change; their state's ASCII bit depends on the code point and the interned bit may be
set later, so the state itself is not a constant.

**Identity guards.** For two references that are neither allocations nor different constants
(`obj_alias` would say `May`), a guard `NE a b` (either operand order) with `a, b < g < at`
proves them different at `at`; `barrier_needed` uses the same fact for an `OBAR` appended at
`at` (a heap store into one generator's image needs no barrier on another). The recorder
emits such guards on speculation (`Recorder::tell_apart`): before an `ILOAD`/`ALOAD`,
`opt::mem::alias_blockers` names the pairs of object refs (the load's object and the object of
a store in between to the same inline slot, field or kind of item array) that keep the load
from being forwarded from an earlier access; when the recording saw every pair hold two
different objects (the addresses noted as `Recorder::get` read the refs from frame slots), it
guards each pair, at most `IDENTITY_GUARDS` per trace and never after a store of the
instruction being recorded (the guard exits to the instruction's start). A failed guard (the
refs name one object this time) re-executes the instruction in the interpreter. Obligations:

- *Representation.* The verifier requires both operands of `EQ`/`NE` to have one type. For the
  heap kinds the register holds the object's address; for `val` the boxed bits, and an
  object's kind (its tag) is fixed at allocation (value.md V2), so `is` is bit equality (V6).
  In both cases equal bits ⇔ the same object, so a passed `NE` proves two objects. `flt`
  refs are never object operands (`NaN != NaN`). Only a guard counts: an `NE` without the
  guard flag computes a value and proves nothing.
- *Dominance.* A trace is straight-line code: an instruction at `at > g` of the same iteration
  runs only after the guard passed. The refs are SSA, so the fact holds for the rest of that
  iteration; the store it is compared against may come before or after `g`. Dead-store
  elimination is the exception that does not need it: it never removes a store with a guard
  between it and the later store (`unobserved`), so an exit always sees the memory.
- *Back-edge.* The pre-roll runs once. In the body a pre-roll ref that is the first operand of
  a `PHI p, q` denotes the loop-carried value, `q` of the previous iteration, so a pre-roll
  guard `NE a b` does not by itself cover a body access. It does because `opt::loop_`
  re-emits every pre-roll guard into the body with substituted operands (skipping only a guard
  whose operands are both invariant, which then holds unchanged): the copy
  `NE subst(a) subst(b)` passed in the previous iteration, and `subst(a)`, `subst(b)` are the
  values `a` and `b` denote in this one. A pass may remove a body guard only by proving it
  (FOLD, CSE with an identical guard); it must never remove one because the pre-roll checked
  the same refs. A body guard never covers a pre-roll access (`g < at`).
- *Allocations.* An allocation (sunk or not) is never decided by `NE`: `fresh_alias` decides
  it (an object defined before it is a different one; one defined after it is the allocation
  only if it escaped, and neither an identity compare nor a `USE` is an escape).
- *Exits.* Position facts change which instructions the trace runs, never what an exit
  writes: forwarding replaces a load by an earlier value and deferral writes the pending
  store at every exit after it, so an `NE` that fails exits with memory exactly as the
  interpreter would have it.

**Class guards.** Two references that are neither allocations nor different constants are
also different at `at` when guards before `at` proved their classes different: `EQ (FLOAD a
hdr.type) Ka` and `EQ (FLOAD b hdr.type) Kb` with `Ka != Kb` (class addresses), or `EQ (FLOAD
(FLOAD a hdr.type) type.version) Va` and the same for `b` with `Va != Vb`, and no instruction
strictly between the earliest and the latest of those loads can change a class: no `CALLS`,
no `CALLG`, no `FSTORE` to `hdr.type` or `type.version`, no raw store of unknown region.
Obligations:

- *Proof.* Were `a` and `b` one object, its `hdr.type` read twice with nothing between that can
  assign `__class__` gives one class, whose `type.version` read twice with nothing between
  that can modify a class gives one tag, so the two guards compared one value with two
  different constants and one of them failed. Version tags need not be unique across classes.
- *What changes a class.* `__class__` assignment and class modification (attribute stores on
  a class, `__bases__`) run only in the interpreter (`CALLG`) or in a helper that may store or
  run Python (`CALLS`); no recorder path stores `hdr.type` or `type.version`, and the rule
  rejects such stores anyway. `CALLN`, `CALLL`, `CALLA` and allocations change no class (the
  same assumption as the `Version` lifetime of `type.version`, which only `CALLS`/`CALLG` kill).
- *Position and back-edge.* As for `NE`: the facts are about object identity, valid wherever
  the guards ran before `at`; loop bodies get re-emitted copies of the class guards.

### 11.2 Range bounds (`IrBuf::range_bounds`, `opt::loop_`)

The recorder (`record::access::range_bound`) proves the items a loop's range iterator has left
in range once. At the first `seq[j]` in a root loop trace whose `j` is the loop's item (the
`SLOAD` of the slot the header's `ITER_NEXT` writes, or the step's `FLOAD it rangeit.current`),
after `GE (CONV j) 0`, when at least 16 items are left and all of them are in range at
recording (fewer items do not repay the bound: it runs once per entry), it emits the iterator's
`hdr.type` guard and state loads `C = current`, `S = step`, `R = remaining`, `GT S 0` (`LT`),
`LE S 2^31` (`GE S -2^31`) and `LE R 2^31`, which keep `(R - 1) * S` below `2^62` (bounding
the step alone would need a small bound, which a sieve's large strides fail at every entry),
`last = C + (R - 1) * S` in `i64`, and two guards: ascending `GE C 0`, `ABC len last`;
descending `GE last 0`, `ABC len (C - S)` (`C - S` is the item just yielded, `>= C`). It
records a `RangeBound { iterator, len, current: j, ascending, members }` naming the step
conversion, the `LE R 2^31` guard, `R - 1`, the product, `last`, `C - S` and the two guards.
The normal `ABC len (CONV j)` follows.

`opt::loop_` uses a bound whose members only one another read (no other pre-roll instruction
and no snapshot names them), whose `j` comes back as the iterator's item (a step's item itself,
or a slot whose loop-snapshot entry is the step's `FLOAD it rangeit.current`), and whose `len`
the body keeps (`subst(len) == len`: no store or call in the loop changes it, so a list
resized in the loop keeps every check): the members are not copied into the body, and neither
is a pre-roll `ABC len (CONV j)` or `GE (CONV j) 0`.

Proof obligations:
- *Iterator invariant.* `current + remaining * step` never changes for a range iterator: a step
  adds `step` and takes 1 from `remaining`, `__setstate__` advances by whole steps, nothing
  else writes them. So every item a step yields after the bound is `C + k * S` with `0 <= k <
  R`: between `C` and `last`. The body's copy of an index check reads such an item (`subst(j)`
  is the item of the iteration's step).
- *Bounds.* Ascending: items `>= C >= 0` and `<= last < len`. Descending: items `<= C <= C - S
  < len` and `>= last >= 0`. When `R` is 0 (the iteration's item is the last), `last = C - S`
  is the item just yielded, so neither guard fails where the per-item checks would pass.
- *Length.* The member and the dropped checks compare against the same `len` ref, which the
  body does not substitute: its value is the pre-roll's in every iteration.
- *Speculation.* A bound is emitted only when it holds at recording; a later failure exits at
  the indexing instruction like the normal check (a loop left by `break` before its last index
  never gets one when its last index is out of range at recording).

### 11.3 Last real uses (`opt::live`)

`last_real_uses(buf)` gives, for every instruction, the last instruction that reads its value
as an operand (a `CARG` stands for its call; a `PHI` reads at the back edge); `snapshot_only`
lists the values some snapshot still holds after that point. A register allocator may keep
such a value in a spill slot from its last real use on and never reload it for the code that
follows: only an exit reads it.

### 11.4 Allocations a generator image carries (`opt::loop_`, `opt::sink`)

`yield from (x, x + 1)` in a generator inlined into a loop (bench/generators.py `expand`)
stores a fresh tuple's iterator into the generator's image every iteration, and the next
iteration reads it back, finds it exhausted and drops its sequence. Four rules let both
allocations sink; each is stated with what it must hold.

**(a) The carried allocation (`loop_::carried_unbox`, `opt::mem`).** In the loop body, `UNBOX p`
of type `t`, where `p` is a pre-roll `BOX a` carrying the `PHI` flag and `a` a pre-roll
allocation of type `t`, is `a` (a loop-carried value, `PHI a b`). *Holds:* in the body `p` is the
previous iteration's box: `p` itself in the first iteration, the body copy of `p` later; the
copy of `BOX a` is `BOX (copy of a)`, since FOLD never changes a fresh allocation or its box
(checked once the body is complete, else the loop is abandoned with `CarriedBox`). The
unbox's type guard holds on a box of an allocation of its type. Loads from the carried `a`
then forward through the pre-roll as for any loop-carried object (§10: the body replays the
pre-roll, so the value of `a.f` at the loop head is the pre-roll's last store to `a.f`, a
`PHI` of it and its copy); `opt::mem` also knows a fresh `NEWITER`'s class
(`IrBuf::note_iter_class`, set by the recorder) besides its sequence and index (0). The
exhaustion check reads class, index and `tuple.len` as constants and folds.

**(b) Stores into the carried object.** The body's `FSTORE (FREF a seqit.sequence) None` is a
store into a sunk allocation (owner `a`): an exit in the body that materialises the previous
iteration's object replays it after `a`'s pre-roll stores when the snapshot comes after it
(`sunk_object` replays the stores before the snapshot's first instruction), so the object is
what the interpreter had there. A snapshot before it is the state before the step, which the
interpreter re-executes.

**(c) Sinking through boxes.** `BOX a` of an allocation is the allocation as a `Value`: it
escapes when the box does (a box marks its allocation only when marked itself), a `PHI` of two
boxes of allocations is a `PHI` of the allocations, a snapshot entry of a sunk allocation's box
names the allocation (`SINK`), and the box of a sunk allocation gets `RID_SINK`.

**(d) The image store deferred.** An image slot of generator `g` (`ASTORE` through `AREF (FREF g
gen.image) KI64 k`) is a *carrier* when the trace stores it exactly twice, `s0` in the
pre-roll and `s1` in the body, each an allocation (or its box) made before the store, `a` and
`b` of one opcode; `g` is loop-invariant; an `ALOAD` of the slot precedes `s0`; every store
that may write `g.image_top` stores a `K32` above `k`; and after `s0` no call
(`CALLL`/`CALLA`/`CALLS`/`CALLG`) and no load or other store that may alias the slot follows.
When `a` and `b` sink, `s0` and `s1` get `RID_SINK` and each snapshot an exit can leave
through after `s0` gets the deferred store `S g@k = a~` (up to `s1`; in the body the previous
iteration's object) or `b~` (after it), unless a marker of `g` in the snapshot lists slot `k`
or has its image top at or below `k`. Otherwise both allocations are marked and the stores
stay. The loop optimiser gives the objects a carrier may rebuild their `PHI`s
(`loop_::image_carried`: the pre-roll allocation stored into an image slot, the values
stored into it, its sequence, transitively), so a pair whose left object an exit in the body
rebuilds has corresponding stores (§5.6); a pair (and a carrier) whose left object no
exit in the body rebuilds needs none: that object is never rebuilt, and stores into it are
never replayed.

*What the exits must hold.*
- *Order.* An exit materialises the snapshot's sunk objects first (the loop frame published,
  every register and spill slot scanned, the objects rooted), then writes the deferred stores
  with their barriers, then the generator markers' image entries, which win over a deferred
  store to the same slot. `gen.image_top`, `gen.state` and `gen.pc` are never deferred
  (`opt::defer` refuses them), so they are in memory when an exit's allocation collects.
- *Collections while the store is pending.* Until an exit writes the slot it still holds a
  value a real store or the interpreter wrote: the slot was below the image top at entry (the
  trace loaded it), and every image-top store of the trace keeps it below, so the collector
  traces it every time and the value stays a valid, live object (an older iterator, kept one
  cycle longer). This is why the image store, alone among deferred stores, may be pending
  across an allocating exit or an allocation in the trace; calls stay refused because a
  helper or the interpreter could read the image itself.
- *Omitted entries.* A slot at or above a marker's image top is dead at that pc
  (`Code::live_top`: never read before it is written); the stale reference it keeps is valid
  as above. A slot a marker lists is written by the marker's entry after the deferred stores.

*What stays forbidden.* Deferring any field or inline store across a collection point (an
allocation in the trace, an allocating exit, including one whose only allocation is a
carrier's object), and deferring a generator's `image_top`, `state` or `pc`; an image store
followed by a call, by a possible reader of the slot, or by an image-top store that does not
provably keep the slot traced; an image store of a value that is not a sunk allocation (the
heads' machine code makes no image store); a carrier's entry in a snapshot that `SNAP_SYNC`
or `CALLG` uses.

*Exits that restore generator frames.* A carrier's entry may go into any snapshot, those with
generator markers included. In a generator pipeline those are the filters' side exits, taken
every few iterations; their side traces inherit the carried objects (§5.11) instead of
materialising them, so only exits without a side trace build them (x2-w46, before the
inheritance, paid +34 % for that on generators).

### 11.5 Counter bounds (`opt::narrow::bound_counters`, `opt::loop_`)

`opt::narrow` turns an `ADDOV`/`SUBOV` with a constant into `ADD`/`SUB` when a compare guard
bounds its operand (the module documentation). A counter without a guard of its own (`s += 1`
beside `i += 1` under `while i < n`) is bounded through the guarded one. Right before `LOOP`,
after the loop snapshot, `opt::loop_` calls `bound_counters` on the pre-roll:
- a *counter* is a slot whose loop-snapshot entry is `ADDOV`/`ADD` of the slot's own header
  value (`SLOAD`, or `UNBOX` of one) and a positive constant `k`;
- a counter `i` is *guarded* when a pre-roll guard `i' < n` (strict) holds for its end value
  `i'`, with `n` a constant or the header load of a slot the loop does not change;
- for every other counter `s` with the same `k` (not guarded itself), it emits in `i64`
  `CONV s0`, `CONV i0`, `c = s0 - i0`, `c + n` and the guard `LE (c + n) (INT_MAX - k + 1)`,
  covered by the loop snapshot and never copied into the body, and records a
  `CounterBound { carried: s', step: k, guard }` (`IrBuf::counter_bounds`).
  When bounds were emitted, `LOOP` opens a separate snapshot of the same guest state:
  preheader guards exit before the PHI register shuffle, body guards after it.

A pre-roll with a `CALLG` gets none. `narrow` then narrows a body `ADDOV s', d` with
`0 < d <= k`.

*Proof.* Both counters gain `k` per iteration from the same header state, so `s - i = c` at the
end of the pre-roll and of every iteration. A body iteration runs only after the previous one
(or the pre-roll) passed `i < n` on its `i`, so its `s' + d <= (n - 1 + c) + k`, which the
guard keeps at or below `INT_MAX` (`c + n` is exact in `i64`: both are immediate ints). When
the guard fails the exit restores the loop snapshot, the state at the loop header, and the
interpreter goes on with checked arithmetic. Loop rollback (`loop_undo`) drops the guard and
its bounds with the instructions above `invar`.

Tests: `opt::narrow` (`a_counter_in_step_with_a_bounded_one_is_narrowed_in_the_body`,
`narrowed_counters_agree_with_checked_ones`: differential through the reference interpreter,
also at the int limit).

**Phases.** `bound_counters` also returns the *phases* of each counter with a loop-invariant
limit (a constant, an unchanged header slot, or an immutable invariant length): a base of the
counter's strip (its header value, or an intermediate update) that a guard admits against the
limit, from that guard on. The header value is admitted by the previous back edge's guard. A
guard may be strict (`<`, `>`) or inclusive (`<=`, `>=`); an inclusive phase becomes strict
after a later guard `NE base limit` (either order), whose body copy compares the same values.
Only strict limits bound other counters (above).

A counter may also advance by a loop-invariant int `s` (`i += s`: every update of its strip a
checked `ADDOV` of the counter and the same `s`, a load of an unchanged header slot or int
arithmetic of such). Its direction is its first limit's (`i < n` ascending, `i > n`
descending; limits the other way are ignored), which a guard on the sign of `s`, `GT s 0`
(`LT s 0`), checks under the loop snapshot before `LOOP`; its phases are then those of a
constant step of that sign. Such a counter bounds no other counter. *Proof:* with the sign
guarded, every update moves the counter strictly in its direction, which is all the phases
and the index proofs below use of a step (`narrow::terms` bounds the update itself, `i + s`,
as an `ADDOV` of an invariant). A loop entered with `s` of the other sign or zero (one that
would never reach its limit) leaves at the guard every time and runs its checked iteration.

**Terms (`narrow::terms`).** For an ascending counter an index or update is one or two
*terms*: `k * base + c` (`k >= 1`) through checked `ADDOV`/`SUBOV` of constants, `MULOV` by
positive constants and at most one `ADDOV` of a loop-invariant value `inv` (a constant, a load
of an unchanged header slot, or int arithmetic of such; the term then adds `f * inv`), or the
arms of one int `SELECT` on a `CMPEQ`/`CMPNE`, each such a term or a constant. Where an arm is
taken only when `base != limit` (the `SELECT`'s condition compares the two), its inclusive
phase is strict. An arm's term holds only where it is taken; the pre-roll may have taken the
other arm.

**Counted index checks (`opt::loop_`).** A pre-roll `ABC len (CONV key)` is not copied into
the body when `len` is invariant and `key` is an admitted base plus a constant shift, or its
terms all qualify (no arm with `inv`, constant arms `>= 0`). One group per counter, limit,
length, `k` and `inv`; after the pre-roll, under the loop snapshot:
- ascending: `ULE (k * limit + f * inv + high) len` in `i64`, `high` the largest `c + 1 - k +
  k * inclusive` (a base is at most `limit - 1 + inclusive`); when the limit is the length
  itself (no `inv`) only shifts with `high <= 0` are proved, needing no guard (other indices
  stay checked); `GE last ceil(-low / k)` unless every index is exact (a base, or checked
  arithmetic on one, not an arm: a body base exceeds its pre-roll value, so an exact index
  exceeds the one its pre-roll `ABC` checked) or the floor is at most 0 and a pre-roll guard
  or `ABC` proved the header or closing value nonnegative (`bases_nonnegative`);
- descending (shifts only): `GE limit (-1 - low)`, `low` the least shift minus 1 for an
  inclusive phase; the pre-roll's `ABC` of the largest shift covers the upper ends;
- a constant arm `c`: `ULE (c + 1) len`.

A failed guard leaves at the loop header; it may fail where no iteration's check would (a
loop that leaves early), never the other way.

**Falling indices (`loop_::descending_index`).** A pre-roll `ABC len index` that no group
takes, whose index falls as an ascending counter rises (`s[last - i]`), is not copied into
the body either: `index = value - base + c` (`loop_::falling`: `CONV` of an int
`SUB`/`SUBOV` of `value` and `base` under direct constant updates, or the `i64` `SUB` of two
converted ints plus a `KI64`), `value` loop-invariant (`narrow::invariant_value`), `base`
admitted by an ascending phase, `len` invariant. Of the ascending phases admitting a base
`base + d` before the `ABC` (`narrow::offset_from`, through at most four exact direct
updates), the one reaching furthest gives `reach = c + d - inclusive`; after the pre-roll,
under the loop snapshot, one guard per (`value`, limit, reach) `GE (CONV value + reach + 1)
limit` in `i64`. *Proof:* a body base exceeds its pre-roll value, so a copy's index is at
most the one the pre-roll's `ABC` checked, below `len`; the phase's base is at most `limit -
1 + inclusive`, so the index, `value - (base + d) + c + d`, is at least `value + reach -
limit + 1 >= 0`.

**Affine counter arithmetic (`narrow::bound_affine`).** A pre-roll `ADDOV`/`SUBOV`/`MULOV` whose
terms are constants (in the int range) or ascending-phase terms is copied into the body as
plain `ADD`/`SUB`/`MUL` under guards after the pre-roll: without `inv`, one `LE limit K` per
limit, `K` the least `(INT_MAX - c) div k + 1 - inclusive` (none when `K >= INT_MAX`; a
constant limit checked at compile time); with `inv`, `LE (k * limit + f * inv + c + k *
(inclusive - 1)) INT_MAX` in `i64`. *Proof:* a body base exceeds its pre-roll value, so a term
of a single arm exceeds the pre-roll instruction's checked result (no underflow); an arm of a
`SELECT` needs nonnegative bases (`bases_nonnegative`) and no `inv`, the term then being at
least `c > INT_MIN`; the base is at most `limit - 1 + inclusive`, where the guard keeps the
term at most `INT_MAX`. A base's `+ 1` under a strict back-edge or bound guard is left to
`narrow`.

**Range advances (`loop_::range_advances`).** A range iterator the loop steps in place (its
object in a header slot the loop does not change, a chain `range_items` accepts: each
`current + step` an `ADDOV` behind `GT remaining 0`, each followed by `remaining - 1`) has its
pre-roll advances copied into the body as plain `ADD`s under two guards after the pre-roll,
`LE end INT_MAX` and `GE end INT_MIN`, where `end = CONV current + CONV remaining * CONV step` of the
chain's first loads (in `i64`; a fast `range_iterator`'s past-the-end value fits it). *Proof:*
each advance runs with `remaining >= 1` and leaves `remaining - 1 >= 0` items, so its result is
`end - (remaining - 1) * step`, between the first `current` (an immediate int, its load
guarded) and `end` (guarded), both in the int range, which is an interval. Every `for` loop
over `range(...)` thus advances without an overflow branch per item.

**Widened conversions (`loop_::widen`, `loop_::widen_cmp`).** A body `CONV int.i64` of exact int
arithmetic (a checked `ADDOV`/`SUBOV`/`MULOV`, exact where the trace goes on; a plain
`ADD`/`SUB`/`MUL`, exact by this contract; a `MIN`/`MAX`; an int `SELECT` of such, four levels
deep) is copied as the same `i64` arithmetic of widened or converted operands, so the indices
of one counter share its conversion and a value stored back each iteration (`min(left + 1, …)`
into a typed array) carries no `<< 17`/`>> 17` shifts; a `MIN`/`MAX`/`SELECT` whose `int`
result stays live in the loop (`loopmap` or non-`CONV` uses) is kept in `int` rather than
duplicated. An `int` `CMPxx` of an unguarded body `CONV i64.int` against a loop-invariant `int`
compares in `i64` against the invariant's CSE'd `CONV int.i64`. A pre-roll instruction FOLD/CSE
returns for a converted operand stands for its previous iteration's value, as for any copy: a
`PHI` candidate. A body snapshot that no copied instruction can exit through (no guard, nothing
but pure, address and non-call load operations, flags 0) gives way to the next one
(`loop_::drop_exitless` and `IrBuf::drop_exitless_body_snaps` after narrowing), so the values
only it held die.

**Wide counter initial values.** Only a slot updated from its own header value can seed
a widened counter. A store entry is not a slot; `j = i + k` does not count as an update of
`j`. The preheader `ADD (CONV first int.i64) k` is available only after body CSE and PHI
selection, and only if neither `first` nor its conversion is carried. The comparison limit
must be invariant. For limits, pointer bases and bounds-check lengths, a load requires an
invariant address and stable contents: bulk list reversal invalidates item loads, and
atomic writes invalidate raw element loads just like ordinary stores.

**Late-last bounds (`loop_::reassociate`).** A body `MIN`/`MAX` of `int`s or `i64`s is copied
with the tree of the same op under it (up to eight leaves) regrouped so that its *late*
leaves come last: direct loop-carried `MIN`/`MAX` recurrences named by `loopmap` (directly or
through `SELECT`/arithmetic, tier 2), or otherwise values loaded from an array the loop also
stores into at a different address (tier 1, an `XSTORE` or `ASTORE` of the pre-roll with the
same element base, excluding same-address read-modify-write loads), or computed from one;
a load's address does not make a value late. Common constant offsets factor (`min(a + k, b + k)
==> min(a, b) + k`), and
a constant offset `+ k` distributes across an inner `MIN`/`MAX` when its arms have distinct
tiers and both shifted arms are provably overflow-free. A recurrence such as
`min(up + 1, left + 1, diag + cost)` or `min(min(up, left) + 1, v)` then passes one comparison
per iteration instead of one per level. Integer minimum and maximum are associative and
commutative, so the result is the same; a tree whose leaves share one tier or none is late is
copied as recorded.

Tests: `opt::loop_` (`a_dp_row_proves_scaled_indices_and_forwards_the_invariant_element`,
`dp_rows_leave_like_the_plain_trace`, `dp_rows_keep_checks_the_proofs_do_not_cover`,
`a_view_the_loop_swaps_is_not_guarded_apart`,
`selected_and_offset_indices_are_proved_through_their_arms`,
`select_rows_leave_like_the_plain_trace`, `select_rows_keep_checks_the_proofs_do_not_cover`,
`select_arms_are_checked_on_their_own`, `a_widened_index_carries_the_pre_rolls_conversion`:
differential, resuming the plain trace after a header exit), `opt::mem`
(`element_stores_through_another_view_spare_loads_only_past_a_span_guard`,
`a_span_guard_ends_at_calls_and_needs_view_element_addresses`), fixtures
`jit_typed_loop_proofs.js`, `jit_js_string_diamonds.js` (widened and late-last bounds over
wrapping `Uint32Array`/`Int32Array` stores) and `jit_py_diamonds.py` (late-last bounds
across the immediate int range).

### 11.6 Predicating counted products (`opt::narrow`)
Predication uses the remaining PHIs and comparisons after narrowing. Widening a strided
array index to `i64` does not prevent a separate `int` counter from proving a product safe.
In a widened strip, a duplicate index addition can reuse an earlier intermediate increment,
not the PHI's back edge.


For a unit-stride immediate integer PHI with a strict invariant upper bound `n` at both
entries, every guarded index is in `[first, n - 1]`. This also holds across unrolled copies
when each increment's input has already passed the bound. For checked sums and differences,
`narrow` can check the two extreme results in the pre-header; for a product it must check
**all four** endpoint combinations unless they coincide. Only when these checks pass can the
loop use plain shifted-immediate arithmetic. An unsigned 32-bit result supplies a static
range, not permission to perform the preceding Number arithmetic modulo 2³². If the same index
addresses an invariant array length, `first >= 0 && uint64(n) <= length` also covers its body
`ABC`s.

Ranges flow through every `int` sum, difference and product of ranged operands, checked or
already plain (a plain one's endpoints are still computed with checked pre-header operations:
they need not be values an iteration takes), so `(i + j) * (i + j + 1)` over an affine,
unchecked `i + j` is covered. A product's range is the `MIN` and `MAX` of its four checked
corners; `NEG` maps `[lo, hi]` to `[-hi, -lo]` after checking `-lo` (which excludes `INT_MIN`);
`PSAR` by a non-negative constant maps both ends. The sign guard of a JS product,
`GE (BOR a b) 0` (`a * b` is `-0` only for a negative factor), goes when pre-header guards
show both lower ends non-negative: then no factor is negative in any iteration. Guards that
are control flow (`if (j > k) break`) stay: a predicate failing at every entry would leave the
loop to the interpreter.

This versioning requires a checked product or at least two checks to eliminate and caps
pre-header instructions.
New guards restore the completed pre-roll's loop-header state on failure; they neither
replay its effects nor materialize values from iterations that did not execute. The predicates
and `LOOP` have separate snapshots of this state because the PHI shuffle can change the
machine locations of the loop-carried values.
