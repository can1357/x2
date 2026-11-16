# 0003 — Handler bodies take their operands as a parameter

## Context

PLAN.md §2.7 writes each opcode once as `unsafe fn op_xxx(st: &mut St) -> Ctl` and generates the
threaded and `match` drivers from those bodies. PLAN.md §2.6 says the `WIDE` prefix "decodes
both words and runs the operation's generic implementation through a slow path; normal handlers
never see wide operands". `abi::St` holds the core word as an `Ins`, whose fields are 8 bits
(A, B, C) and 16 bits (D); it cannot carry the 16-bit A/B/C and 32-bit D of a `WIDE`
instruction. A separate generic implementation per opcode for the wide case would duplicate all
189 bodies, or every body would need a second code path. `slow!` (D2) must also publish the
instruction's first word (the prefix when there is one) as `th.pc`, which the body cannot
recompute once it has fetched an X word.

## Decision

Every handler body is `unsafe fn NAME(st: &mut St, o: impl Operands) -> Ctl` and reads its
fields through `o` (`o.a()`, `o.b()`, `o.c()`, `o.d()`, `o.sd()`, `o.start()`). The drivers
instantiate it with `Narrow` (decoded from `st.ins`, start = core word) in the hot handlers, and
the cold `dispatch::run_wide` instantiates the same body with `WideOps` (prefix + core, start =
prefix). Families share one generic body (`arith::<Form>(st, o, op)`). Normal handlers still
never see wide operands; the wide path is the same source monomorphised once more, out of line.
`St` and the rest of the abi dispatch contract are unchanged.

## Evidence

The stdlib census in report 08 §4.3 found 6 of 97,271 code objects needing `WIDE`, so a cold,
duplicated instantiation costs code size only. `Narrow` is two words (`Ins` and the start
pointer, `pc - 1`) that the optimiser keeps in registers or rematerialises on the slow path; the
hot path reads the same `Ins` fields as before.

## Consequences

- Handler engineers must never call `st.a()` and friends in a body (they ignore `WIDE`);
  `docs/contracts/vm.md` §4 makes this the first rule.
- Phase 5 (code shape): check in `cargo x asm` that `Narrow::start` does not stay live across the
  fast path; it is only needed by `slow!`.
- JIT (PLAN §2.10): the recorder and a trace compiler decode instructions the same way through
  `Operands`; `start()` is the snapshot PC a side exit must restore.

## Alternatives rejected

- A second, hand-written generic implementation per opcode for `WIDE`: 189 duplicated bodies
  that drift apart.
- Widening `St.ins` in `abi`: changes the frozen dispatch ABI and costs a wider register in every
  handler for a 0.006% case.
- Re-dispatching `WIDE` with a temporary re-encoded instruction: impossible, the widened fields do
  not fit an `Ins`.
