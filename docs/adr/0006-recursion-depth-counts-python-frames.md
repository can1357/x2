# 0006 — `Thread.depth` counts Python frames at every frame push

## Context

`docs/contracts/frames-calls.md` F5 gives `Thread` a recursion counter for nested drivers: Rust helpers that call
Python run a nested driver, and "a recursion counter raises `RecursionError`". Python-to-Python
calls never nest drivers, so under that rule `def f(): f()` recursed until the 64 MiB value stack
ran out (hundreds of thousands of frames), while CPython raises at `sys.getrecursionlimit()`
(1000). The corpus tests the limit, including programs that lower it with
`sys.setrecursionlimit`.

## Decision

`th.depth` is the number of Python frames on the value stack, in every driver; the module body is
depth 1. Every frame push counts and checks it against `th.recursion_limit` before the frame
exists: `frame::enter_py` (call handlers), `frame::push_entry` (Rust → Python) and every
generator resume (native and through `SEND`, the first one included, since a resumed frame does
not run `ENTER` again). Past the limit the push raises
`RecursionError: maximum recursion depth exceeded` in the pusher's context. Every pop decrements
it: `RETURN`/`RETURN_NONE`, the unwinder, `YIELD`, generator completion, `pop_entry`. `ENTER` only
checks that the frame fits the value stack (same error), as a backstop. Native nesting
(Rust → Python → Rust) is bounded separately by the native stack budget
(`Rt::check_native_stack`, `RecursionError: Stack overflow (used N kB) …`), as in CPython 3.14.

## Evidence

CPython 3.14.6: with the default limit 1000, `def f(): f()` called from module level runs 999
`f` frames (module + 999 = 1000) and raises on the next push; with limit 50, 49. Running
generator frames count (a generator resumed from a call chain of depth 7 fails at limit 10, not
at 9). Class bodies count, inlined list comprehensions do not, generator expressions do. There is
no headroom for code handling a `RecursionError`: a function at the limit that catches it and
calls another function gets a second `RecursionError`. The failing frame does not appear in the
traceback. `sys.setrecursionlimit(n)` raises `RecursionError: cannot set the recursion limit to
n at the recursion depth d: the limit is too low` when `d >= n`.

## Consequences

- Each Python call pays one load, compare and store on push and one decrement on pop, like
  CPython's `py_recursion_remaining`.
- Every frame-pushing path must use the vm helpers; codegen.md's `ENTER` row and §1.6 say "the
  frame push", and `abi::Thread.depth` documents the new meaning.
- Continuation frames (`CONT`) count like any frame.
- JIT: compiled code that inlines a call keeps the depth exact at side exits (a snapshot
  materialising N inlined frames adds N), or checks the limit for the whole inlined chain at
  trace entry.

## Alternatives rejected

- Counting in `ENTER`: resumed generator frames skip `ENTER`, and the failing frame would exist
  and show in tracebacks.
- Bounding Python recursion by value-stack space only: wrong depth for programs that print or
  depend on it.
- Counting only nested drivers (the original F5 rule): ignores Python-to-Python recursion.
