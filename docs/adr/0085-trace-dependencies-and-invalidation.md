# 0085 — Trace dependencies: invalidation instead of version guards

## Context

Traces guarded every interpreter cache they reused by comparing versions in machine code:
`hdr.type → type.version == K` for a receiver's class, `type.version == K` for a class
constant, a constructor's class or a raised class, `dict.keys_version == K` for the globals,
builtins, module and `__kwdefaults__` dicts whose entry slots they read, `func.version == K`
for inlined defaults. The loop optimiser hoists these out of call-free loop bodies, so they
cost once per entry there; they repeat in every entry trace, stitch trace and side trace, and
after every call that may store or run Python. CPython's tier 2 (type and dict watchers,
`_PyJit_Invalidate`), PyPy (quasi-immutable fields, `GUARD_NOT_INVALIDATED`) and V8 (code
dependencies, lazy deoptimisation) register such facts as dependencies of the compiled code
instead.

Counted on `--jit-dump=ir` of the arm64 build `x2-w1` with `X2_JIT_NODEPS=1` (version
loads; "entry" = before `LOOP` or in a trace without one): `bench/micro/{global_read,call,
method_call,attr_rw}` 1 each at the loop entry (hoisted), `fib` 3, `richards` 116 entry +
11 body in 39 traces, `deltablue` 178 + 15, `raytrace` 154 + 4, `chaos` 28 + 6.

## Decision

1. **What becomes a dependency.** A version compared on a *constant* of the trace: a
   dict's keys version (globals, builtins, module namespaces, `__kwdefaults__`), a
   function's version (inlined defaults), a constant class's version (a constructor's class,
   a raised class); the guard disappears. A receiver's class (instances, and a class
   receiver's own version) keeps its version guard: replacing `hdr.type → type.version ==
   V` by `hdr.type == K` saves a load but retires more instructions on arm64 (a 64-bit
   address is three `movz`/`movk` against one compare with a small immediate); measured
   +8 % instructions on `bench/richards.py`, whose side traces start with such guards.
   **Values stay loads**: a global, builtin or module attribute is read from its entry slot
   and guarded by identity or kind as before, because value stores reach dict entries through
   paths that bypass the dict API (the interpreter's cached `STORE_GLOBAL`/attribute stores,
   traces' own slot stores, `dict::set_value_at`); a key change, which moves slots, always
   goes through it. Everything a trace mutates itself stays guarded (shapes, inline values,
   `__dict__` shadowing, `hdr.type` itself).
2. **Hooks.** `Rt::jit_dep_changed(object)` (objects) is called when a ready class's version
   changes (`slots::type_modified`, for the class and each subclass), when a dict marked with
   `dict::watch_keys_for_jit` (the `MODE_JIT` mode bit) leaves its keys version (a key added
   or removed, a rebuild, clear, merge, watchers set, a lazy-import value stored, instance
   namespace replacement; the mark is cleared at the report), and when a function's version
   changes (`__code__`, `__defaults__`, `__kwdefaults__`, `__closure__`, vectorcall redirect).
   The hook takes the runtime shared, never allocates on the GC heap, runs no Python and
   raises nothing.
3. **Table** (`jit::deps`). The engine maps object addresses to dependent trace ids. A
   recording registers under a pending id and roots the object; its install is refused
   (`dependency changed`) when a dependency changed while it recorded, or (side trace) when
   its parent was invalidated.
4. **Where a trace may rely on a dependency: only where an invalidation closes every way
   in.** That is from the start of a **root trace without `LOOP`** (entry and stitch
   traces, when exit 0 is the first instruction's snapshot and restores nothing) or of a
   **side trace
   linked into its parent's exit stub**, up to the first call that may store or run Python
   (`CALLS` with those effects, `CALLG`). Past that call the recorder guards versions as
   before (the callee may have changed the object and only a guard sees that while the
   trace runs), and so do loop roots (their body runs again after its own calls) and side
   traces entered through a fast exit block's tail (exits inside inlined generator bodies).
   A first version of this ADR read a per-trace validity cell (`XLOAD cell == 0`) after
   every such call instead: on `bench/richards.py` it retired 5–7 % more instructions than
   the guards it replaced (a 64-bit address to materialise per check, each following one of
   the many `CALLS` of its side traces), so checks were dropped for guards.
5. **Invalidation.** The engine takes the object's dependents and marks them invalid; for a
   root trace it unpatches its anchor and fast-entry slot (re-armed with a penalty, not
   counted as a retirement) and writes a jump from its entry to its exit stub 0 (taken
   before anything ran, with nothing restored; links from other traces and its own
   recursion links now leave there). A side trace is unlinked from its parent exit (the
   saved stub bytes come back), whose counter starts over so it may grow a new side trace. A
   trace on the native stack that called the code making the change is past its first such
   call, where it guards. Signal handlers and finalizers run at the poll service, which a
   trace reaches only through `POLL` (an exit) or a Python-running call. An entry that
   cannot be patched or a side trace that cannot be unlinked flushes the engine.
6. **Unstable objects.** An object whose changes invalidated traces twice (`UNSTABLE_AFTER`)
   is guarded by version in later recordings for the rest of the run (kept across flushes).
7. **Flush, collection.** A flush refuses a recording in progress that registered
   dependencies and keeps the table until the machine code is freed (a flushed trace still
   on the native stack may link into one that must still be patched). Dependency objects are trace roots like any constant, so the
   weak roots of `gc.collect()` flush when one dies. `X2_JIT_NODEPS=1` turns dependencies
   off (every version guarded).

## Consequences

- Fewer loads and guards at the start of entry, stitch and side traces, the code entered
  millions of times; loop traces and code after calls are unchanged.
- Class attribute stores, function attribute stores and key changes of marked dicts pay a
  hash lookup in the engine while it runs (an empty table returns at once).
- A trace is now bound to the identity of the classes it guards: dependency objects stay
  alive as long as their traces (until the next flush).
