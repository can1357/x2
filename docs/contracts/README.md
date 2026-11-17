# Frozen contracts

These contracts extract PLAN.md §2 for subsystem implementers. PLAN.md remains the architecture authority.

## Authority order

1. **The pinned oracle (CPython 3.15.2, `corpus/ORACLE`)** decides every language-semantics question. Run the pinned oracle described in PLAN.md §3, rather than arguing from memory.
2. **PLAN.md** decides architecture.
3. **`reports/00…08-*.md`** are background research: LuaJIT evidence with `file:line` citations, Python pitfalls per subsystem, layouts and validation ideas. They predate the decisions in PLAN.md §1 and the choice of Python 3.14. Where they conflict with PLAN.md, PLAN.md wins.
4. **`blueprint/proto.rs`** is compiled, tested seed code for the value representation and dispatch. Start from it.

A change to a frozen contract needs an ADR, written by the orchestrator before the change lands: [`../adr/README.md`](../adr/README.md). Deviations from PLAN.md §2 must record context, decision and evidence in `docs/adr/NNNN-title.md`.

## Index

| Contract | Scope |
|---|---|
| [abi.md](abi.md) | Shared ABI and workspace interfaces |
| [value.md](value.md) | PLAN §2.2: 8-byte NaN-boxed values |
| [heap-gc.md](heap-gc.md) | PLAN §2.3: heap, roots, barriers and collection |
| [objects.md](objects.md) | PLAN §2.4: object layouts and protocols |
| [frames-calls.md](frames-calls.md) | PLAN §2.5: stack, frames, calls and exceptions |
| [bytecode.md](bytecode.md) | PLAN §2.6: instructions, code, caches and verifier |
| [dispatch.md](dispatch.md) | PLAN §2.7: handlers and both drivers |
| [frontend.md](frontend.md) | PLAN §2.8: front-end pipeline |
| [builtins.md](builtins.md) | PLAN §2.9: native functions and stdlib |
| [jit-room.md](jit-room.md) | PLAN §2.10: properties reserved for a future JIT |
| [jit.md](jit.md) | Phase 9: hot counters, dispatch modes (record, trace), the trace recorder, guards, snapshots, exits |
| [vectors.md](vectors.md) | Oracle-generated semantic vectors |
| [gc.md](gc.md) | `gc` crate API: allocation, kind registration, roots, stress mode, verifier |
| [objects-api.md](objects-api.md) | `objects` crate shared layer: runtime context, error model, type registry, cross-type dispatch |
| [codegen.md](codegen.md) | Opcode semantics and the lowering of every Python construct; compiler work packages |
| [vm.md](vm.md) | `vm` crate: thread state, frames, handler and slow-path conventions, calls, unwinder, generators; handler and builtins work packages |
| [corpus/README.md](../../corpus/README.md) | Corpus admission, blessing and execution |
