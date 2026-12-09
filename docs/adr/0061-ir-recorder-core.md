# 0061 — The IR recorder core: loop closing, specialised truthiness, numeric-loop JIT limits

> **Superseded in part:** the numeric-loop JIT limits below no longer hold: function-entry root traces, calls into Python and returns are recorded (`docs/contracts/jit.md` §14).

## Context

The trace recorder (`crates/jit/src/record/`) ports the core of LuaJIT's `lj_record.c`.
It runs at the recording dispatch state's `RecordSink::before`/`after` hooks
(`docs/contracts/jit.md` §5) and builds the IR of `docs/contracts/jit-ir.md`. Some of
LuaJIT's choices change on x2's interpreter, and the numeric-loop JIT leaves some parts out.

## Decision

- **No `LOOP` from the recorder.** A loop trace ends where control returns to the loop
  header in the loop frame. The recorder emits the closing snapshot at the header (the state
  after one iteration), then a `POLL` guard on it. `LOOP`, the copied body and the `PHI`s
  are produced by the loop optimiser (`opt/loop_.rs`, ADR 0062), as `lj_opt_loop` does in
  LuaJIT. The recorder runs it at the close; the trace it closes is one iteration that leaves
  through its last snapshot. It stays that way when the loop optimisation fails, and is kept
  as `Finished::plain` in every case. The reference interpreter replays it with
  `ExitKind::End`, and the recorder's tests compare that against the interpreter.
- **Outcomes come from `after`.** Branch direction, comparison results, and whether integer
  arithmetic stayed in the 47-bit range are read from the instruction's observed effect. They
  are not predicted, so the recorder needs no LuaJIT `postproc` fix-ups.
  - Operand loads and type guards are emitted in `before`, from the slots as they were
    before the instruction ran.
  - Every guard of one bytecode instruction shares one snapshot: the state before the
    instruction (LuaJIT's lazy `needsnap`). Slot writes come after the instruction's guards.
- **Specialised constants.** A slot holding `True`, `False` or `None` is loaded with a guard
  on that exact value, and the slot then reads as the constant: LuaJIT's canonical
  `nil/false/true`. Truth tests of such values, of `int` and `float`, of exact
  `list`/`tuple`/`dict` (by length), of exact big ints and of functions are inlined. Every
  other truth test (`str`, instances) is a `CALLG`.
- **Numeric-loop JIT limits.**
  - Only loop traces are recorded; function-entry anchors are refused at start.
  - A `RETURN` in the loop frame aborts the recording (`loop frame left`).
  - An instruction that leaves the loop frame aborts (`call into Python`), because a
    `CALLG` that pushes a Python frame would always take its sync exit. This covers calls
    to Python functions and dunder continuation frames.
  - Instructions that run while another one is executing are not recorded: Python run by a
    native call under a nested driver, run by a `CALLG`'d instruction.
  - Code without `OPTIMIZED` (module and class bodies) is not recorded.
- **Snapshots.** A snapshot lists the slots the trace has written that are live at the
  snapshot's pc (`compiler::live_sets`); an unmodified `SLOAD` of its own slot is left out.
  This matches LuaJIT's sparse snapshots, with x2's exact live sets in place of
  `snap_usedef`.

## Consequences

- A trace whose slot types change around the loop (e.g. an `int` that becomes a `float`) is
  recorded. The loop optimiser must detect the type instability (LuaJIT `TYPEINS`).
- Loops whose body calls Python functions are not compiled until inlined frames exist.
