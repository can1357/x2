# 0005 — Frame top is `BASE + max(framesize, nargs)`; 16-byte exception entries

## Context

`docs/contracts/frames-calls.md` F1: the collector scans `[stack_start, top)` with
`top = th.base + code(th.base[-2]).framesize`, then fills `[top, high_water)` with `None`. F2
makes calls zero-copy: the caller's argument window becomes the callee's first slots. A call may
pass more positional arguments than the callee has slots: `def f(*args)` called with 100
arguments has a small `framesize`, but its 100 arguments sit at `BASE[0..100]` until the binder
packs the excess into the `*args` tuple. The binder allocates, so a collection can run while
those arguments lie above `BASE + framesize`, where F1's rule would treat them as stale and clear
them. The same holds for an `ENTRY` frame pushed by Rust with many arguments.

The original frame design also described exception-table entries as `{start, end, target, exc_dst, …}`
(24 bytes). The compiler crate's `ExceptionEntry` is `{start, end, target, exc_dst}`, four `u32`s.

## Decision

The collector's top for the innermost frame is
`BASE + max(code.framesize, FrameInfo.nargs)` (`vm::frame::frame_top`), clamped to `stack_end`;
the bottom sentinel frame (no function) has `top = BASE`. Paths that bind into a window first
copy the arguments into rooted scratch slots, and paths that bind before pushing set
`nargs = 0`, so the extension only covers arguments that are really live.

Exception tables store the compiler's 16-byte `ExceptionEntry` records unchanged; lookup is a
binary search on `start` (`Code::handler_at`).

## Evidence

`crates/vm/tests/binder.rs` (`star_args_collects_the_excess`) binds an excess-argument call under
`gc_stress` (a collection at every allocation) and verifies the heap afterwards. The four fields
are everything the unwinder reads (codegen.md §1.3); regions are already flattened, so no depth
or nesting field is needed.

## Consequences

- The scan may keep a few stale argument values alive until the frame returns; harmless.
- Generations and incremental marking: the stack extent rule stays the same; the
  high-water clearing still bounds stale slots.
- JIT: a trace's frame snapshot must record `nargs` along with `framesize` for frames whose
  binder has not yet run (only at call boundaries); after binding, `framesize` suffices.
- If an exception entry ever needs more data (for example a stack depth for a future
  register-saving JIT exit), the table format changes in the compiler and in `Code` together.

## Alternatives rejected

- Copying excess arguments to the heap before binding: an allocation per `*args` call and a
  copy that F2 exists to avoid.
- Making every caller reserve `max(nargs, framesize)` slots: the caller cannot know the callee's
  frame size at compile time.
- Padding exception entries to 24 bytes: no field to put there.
