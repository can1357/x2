# 0173 — Stable thread blocks under the GIL (FT1)

## Context

ADR 0088 kept a single active thread slot at the interpreter's address, copying it to and from each parked thread at a GIL hand-off. ADR 0123 stages permanent per-thread storage first, in the default build. Keeping their addresses independent is also a prerequisite for the later parallel-mutator build.

## Decision

- A boxed `Interpreter` owns the shared object runtime and heap, modules, GIL, thread registry and one engine for both native tiers. A boxed `ThreadState`, one per OS-thread attachment to that interpreter, holds its ABI thread, runtime context, VM locals, value stack and native per-thread data. Handlers and native helpers follow explicit links. `Thread::interp` reaches shared state with one load; baseline code hoists that load for shared fields.
- Keep the eval breaker and cached Python recursion limit directly in each ABI `Thread`. Send GIL-drop requests to the holder, asynchronous exceptions to their target, and signals, C pending calls and remote scripts to main. Publish interpreter-wide collector work to all attached blocks; a new block inherits pending shared work and the current recursion limit. Changing the limit refreshes every block under the GIL. Trace polls still read just the low byte.
- Taking the GIL selects the existing block, updates native stack-scan ownership and refreshes stale dispatch modes. It does not copy registers, exception state, runtime locals, JIT words or C scopes. The collector scans every registered block's value stack and precise roots, plus the native range published by each parked block. C scopes hold the current binding's reborrow on the calling OS thread.
- A child of `fork()` retains the fork caller's block, replaces process-local lock state, and retires the absent threads' state without running their Python. Keep the code generations that the survivor can still return into.

## Consequences

This amends the active-slot arrangement in ADR 0088, the identity of the interpreter in ADR 0089 and the runtime access part of ADR 0113. GIL ordering, shared JIT code, allocator cursors, write barriers and the public C ABI do not change. There is no `free-threading` feature in FT1.

C API data accessors that CPython implements as macros (`PyBytes_AS_STRING`, `PyCapsule_GetPointer` as NumPy calls it around `realloc`) keep working with the GIL released: the release-build runtime lookup does not require the caller to hold the GIL, as before FT1.

## Evidence

Linux x86-64, retired instructions against the same tree without FT1 (`target/insn.py`, 20 kernels):

- Defaults: every kernel within +0.5%; nbody −3.4%, generators −1.6%, fannkuch −1.5%, exceptions_hot −1.4%, deltablue −1.3%.
- Interpreter alone (`--jit=off --baseline=off`): every kernel within +0.8% except richards +1.4% (5,950 → 6,032 M), accepted by the user on Nov 19 against the plan's ≤ 1%; method_calls −5.8%, fannkuch −1.4%.
- Thread hand-off (two threads alternating through a lock pair, 100,000 times): 788 → 668 M instructions, best wall 929 → 840 ms.

Gates: corpus 2105/2107 with 0 unexpected in seven modes, workspace tests, C/Cython/abi3 suites, 13 stable-ABI wheels, NumPy 137/137 modules in three modes, environment scans with and without `--gc-verify`.
