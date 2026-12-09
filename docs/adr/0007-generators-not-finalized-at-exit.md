# 0007 — Suspended generators are not closed at exit before the finalizer queue

## Context

x2's collector runs finalizers and weakref callbacks deferred at safepoints, from a finalizer
queue that does not exist yet. CPython closes a suspended generator when its last reference goes
away (reference counting) and, at interpreter shutdown, for those still alive; either way its
`finally` blocks run. The collector has no finalizer support yet (`GcFlags::FINALIZED` is
reserved), so the interpreter cannot learn that a generator died, and it keeps no list of live
generators.

## Decision

Until the finalizer queue exists, suspended generators, coroutines and async generators
are not finalized: neither when they become unreachable nor at exit. `vm::generator::finalize(vm,
object)` implements CPython's `_PyGen_Finalize` (close the object; hand an async generator to
its `sys.set_asyncgen_hooks` finalizer; report a never-awaited coroutine), ready for the queue to
call. Explicit `close()`, `with`, `contextlib` and exhausting the generator behave exactly as in
CPython.

## Evidence

CPython 3.14.6 prints `cleanup` for
`def g():\n try: yield 1\n finally: print("cleanup")` with `x = g(); next(x)` at shutdown (after
the program's last line), and immediately when the generator is not bound to a name. Both are
reference-count or shutdown timing; refcount-visible behaviour is a non-goal of x2 and
the corpus lint rejects `__del__` and timing-dependent finalization, so admitted tests do not
rely on either.

## Consequences

- A program whose output depends on an abandoned generator's `finally` block differs from the
  oracle until the finalizer queue exists; such tests should not be admitted (they depend on refcount timing).
- The finalizer queue must: give the generator families a finalizer flag at creation, enqueue unreachable
  suspended objects instead of freeing them, run `generator::finalize` at a safepoint, and at
  exit finalize every still-suspended object in creation order (CPython's shutdown order is not
  specified; the corpus must not depend on it).
- No speed or JIT impact.

## Alternatives rejected

- Tracking every live generator in a list and closing them at exit: a strong list keeps them all
  alive (a leak for long-running generator-heavy programs) and still misses the
  unreachable-during-run case; a weak list needs the finalizer machinery anyway.
- Closing at exit only those still referenced from `__main__`: arbitrary, and still not CPython's
  behaviour.
