# 0044 — `frame.f_locals` is a write-through `FrameLocalsProxy` (PEP 667)

## Context

Since CPython 3.13, `frame.f_locals` of a function frame is a `FrameLocalsProxy`: a mapping
that reads and writes the frame's fast locals and cells, keeps keys that are not locals in a
per-frame dict, and outlives the frame (the frame object takes a copy of the locals when the
frame finishes). `locals()` in a function is a fresh snapshot dict per call. `types.py` 3.15
exports the type as `types.FrameLocalsProxyType`; `pdb`, `bdb` and debuggers write locals
through it. x2 frames are register windows on a value stack, and `sys._getframe` built frame
objects with a snapshot dict, so writes were lost and the type was `dict`.

## Decision

- `FrameLocalsProxy` (`crates/vm/src/traceback/locals_proxy.rs`) ports CPython 3.15.2's
  `Objects/frameobject.c` proxy: its methods, argument errors, `|`/`|=`, comparisons, repr with
  recursion guard, unhashable, not subclassable, registered as `collections.abc.Mapping` by the
  standard library. The addressable locals are the fixed slots `0..nlocals` (a slot holding one
  of the code's cells reads and writes the cell) and the closure cells; compiler temporaries
  (`.`-prefixed names) are hidden. Other keys go to the frame object's extra-locals dict.
- A running frame has at most one frame object: a registry by `BASE` holds it while the frame
  runs (so `sys._getframe()` returns the same object, as in CPython; ADR 0075 makes it a list
  ordered by `BASE`, and the popped frame's object also takes its final position and its
  caller's object as `f_back`). When the frame is popped
  (`RETURN`, the unwinder, an unrun `ENTRY` frame) the frame object receives a copy of its
  fixed slots and leaves the registry; the proxy then reads and writes that copy. `PY` and
  `ENTRY` frames with a frame object carry the `FrameInfo` flag `INFO_FRAME_OBJECT` (bit 15,
  free for those kinds), which `RETURN` already loads; `CONT` frames keep continuation data in
  those bits, so their `RETURN` checks a per-thread count of registered `CONT` frames; the
  unwinder uses the same two tests.
- Generator frames read and write the running frame or the generator's image.
- Module and class bodies keep returning their namespace. `locals()` in a function is a fresh
  dict of the bound locals followed by the frame's extra locals.

## Evidence

Probed on 3.15.2 (`crates/builtins/tests/frame_locals.rs` passes unchanged on the oracle):
every method and error message, write-through to fast locals, cells and free variables,
final locals after return, `clear()` of an executing and of a finished frame, extra locals
in `locals()`, generator frames, a trace function writing a local, writing a deleted local.

## Consequences

Deviations from CPython:
- Superseded by ADR 0075: a traceback's frame object (`tb_frame`) was made after its frame was
  popped, without locals. It is now the frame's own frame object, which keeps them.
- CPython hides the variables of inlined comprehensions that shadow a local (`CO_FAST_HIDDEN`).
  (x2 ordered locals by fixed slot; ADR 0075 orders them by `co_localsplusnames`, as CPython.)
- Superseded by ADR 0075: `f_back` of a frame object was set when the object was made (the
  whole chain at once). For a running frame it is now computed on access; a popped frame's
  object keeps the caller's.

Speed: a `RETURN` tests one more bit of a header word it already loaded; frames with a frame
object take one out-of-line call when popped. `sys._getframe` no longer snapshots every
frame of the chain.

## Alternatives rejected

- A snapshot refreshed at every access, without an exit hook: the locals assigned after the
  last access would be lost once the frame returns, and a later frame at the same `BASE`
  could be mistaken for the old one.
- A new frame kind or header word for frames with frame objects: an ABI change for every
  frame push and for the JIT.
