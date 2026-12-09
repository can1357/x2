# 0023 — Feeding generators to native consumers in one activation; only the live image prefix is initialised

## Context

`docs/contracts/frames-calls.md` F8: generators own a saved slot array; a resume copies it onto the stack as a
`GEN` frame and a yield copies it back. Native consumers that only collect the items
(`list(g)`, `tuple(g)`, `sorted(g)`, `"".join(g)`, `list.extend(g)`, which reach `list::extend_iterator`, and `sum`/`min`/`max`/`any`/`all` and
set/dict construction, which pull per item) paid, per item, a native-stack check, a recursion-depth push, the
image copy in, a nested driver entry (`run_nested`: native floor capture, driver set-up), the
copy back, the driver exit and the `send`/`outcome` classification. json_encode's
`",".join(encode(x) for x in value)` and the generator benchmarks spend most of their
generator time there. Separately, `generator::alloc` wrote `UNBOUND` into all `framesize`
image slots and retirement wrote `None` into all of them (deltablue profiles show
`memset_pattern16` from both), although a fresh frame's non-parameter locals are set by
`ENTER` and a finished generator's image is dead.

## Decision

1. **Feed.** `generator::consume(vm, object, sink)`, installed as the runtime's generator
   consume hook (`Rt::set_generator_consume_hook`, reached through `container::consume` by
   `list::extend_iterator` and the per-item consumers), resumes an exact generator once in a
   nested driver with `INFO_NATIVE_RESUMER | INFO_FEED_RESUMER`. A `YIELD` in such a frame offers
   the item to the consumer's `GeneratorSink` (reached through a pointer in `GenCore`) and, when
   it is taken, continues at its resume point with `None` written to its send slot: the frame
   stays on the stack, nothing is copied back, the driver is not left. This deviates from F8
   (a yield copies the frame back) for this resumer only. It is unobservable: a sink never runs
   Python code, so between two items the per-item protocol runs none either; the generator is
   `Running` during its own code either way; a sink that stops, declines an item (it needs the
   general protocol, e.g. a user `__add__`) or raises leaves the object suspended normally at
   that `YIELD`, where a per-item consumer would leave it; exceptions leave the frame through
   the unwinder as before; and a return value is dropped as `gen_iternext` + a consumer
   catching `StopIteration` drop it. Not used for coroutines, async generators, a running
   generator, or while tracing/monitoring is active (`vm.tracing_active()`), which report every
   resume and yield.
2. **Live image prefix.** Only `[0, image_top)` of the image is initialised and traced.
   `alloc` uses one uninitialised allocation, zeroes the fixed-size core and writes no image
   slot; the binder's `set_slot` calls initialise the prefix (gaps get `UNBOUND`); a
   suspension lowers the top to the `YIELD`'s live top (and clears nothing unless a frame
   object exists); retirement sets the top to 0 without writing. Frame objects (`f_locals`
   reads the image) keep their old view: `set_frame` fills the slots above the top once
   (`UNBOUND` before the first run, `None` after) and suspensions keep them `None` from then
   on.

## Consequences

- One driver activation per `list(g)`/`join(g)` instead of one per item; generator creation
  and retirement no longer touch the image beyond what the binder writes.
- Consumers whose step can run Python for some item fall back per item: the sink declines
  that item, the consumer handles it with the general protocol and re-enters `consume` for the
  rest, so the observable order (generator code vs. the consumer's dunder calls) is unchanged.
- Readers of the image other than `push_frame`, `delegate`, `throw`/`close` (which read
  through `image_slot`, `None` above the top) and a frame object's `f_locals` must respect
  `image_top`.
