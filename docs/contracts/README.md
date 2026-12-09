# Contracts

These contracts specify the interfaces and invariants of each subsystem.

## Authority order

1. **The pinned oracle (CPython 3.15.2, `corpus/ORACLE`)** decides every language-semantics question. Run the pinned oracle rather than arguing from memory.
2. **The contracts and the ADRs (`docs/adr/`)** decide architecture.
3. **`reports/00…08-*.md`** are background research: LuaJIT evidence with `file:line` citations, Python pitfalls per subsystem, layouts and validation ideas. They predate the architecture decisions and the choice of Python 3.14. Where they conflict with the contracts, the contracts win.
4. **`blueprint/proto.rs`** is compiled, tested seed code for the value representation and dispatch. Start from it.

A change to a contract needs an ADR before the change lands: [`../adr/README.md`](../adr/README.md). Deviations from a contract must record context, decision and evidence in `docs/adr/NNNN-title.md`.

## Index

| Contract | Scope |
|---|---|
| [abi.md](abi.md) | Shared ABI and workspace interfaces |
| [value.md](value.md) | 8-byte NaN-boxed values |
| [heap-gc.md](heap-gc.md) | Heap, roots, barriers and collection |
| [objects.md](objects.md) | Object layouts and protocols |
| [frames-calls.md](frames-calls.md) | Stack, frames, calls and exceptions |
| [bytecode.md](bytecode.md) | Instructions, code, caches and verifier |
| [dispatch.md](dispatch.md) | Handlers and both drivers |
| [builtins.md](builtins.md) | Native functions and stdlib |
| [jit-room.md](jit-room.md) | Properties reserved for a future JIT |
| [jit.md](jit.md) | Hot counters, dispatch modes (record, trace), the trace recorder, guards, snapshots, exits |
| [vectors.md](vectors.md) | Oracle-generated semantic vectors |
| [gc.md](gc.md) | `gc` crate API: allocation, kind registration, roots, stress mode, verifier |
| [objects-api.md](objects-api.md) | `objects` crate shared layer: runtime context, error model, type registry, cross-type dispatch |
| [codegen.md](codegen.md) | Opcode semantics and the lowering of every Python construct; compiler modules |
| [vm.md](vm.md) | `vm` crate: thread state, frames, handler and slow-path conventions, calls, unwinder, generators; handler groups and builtins |
| [corpus/README.md](../../corpus/README.md) | Corpus admission, blessing and execution |
