# 0093 — Native consumers of a generator expression are recorded with the body inlined

## Context

`all(v.stay for v in inputs)` in a hot method (deltablue's `recalculate`, 0.9 M calls) cost a
`CALLG` step of the builtin, a generator object, the native consumer's nested activation and an
entry into the expression's fed loop trace for every call: rewriting the two consumers of
`recalculate` as plain loops took deltablue from 7.89 G to 4.47 G instructions. The recorder
could not record the body: a native call's nested activation suspended the recording, and an
exit in the middle of a consumer cannot be resumed (the consumer's state lives in Rust).

## Decision

- **Recognised shape.** In the loop frame, `GET_ITER` of an exact list, tuple, str, dict or
  range (a fresh iterator: the mark), the `CALL` of the expression's function right after it
  (left unmade: its register holds nothing in the slot map), then the `CALL` of `all`, `any` or
  `sum` on it.
- **Recording.** The body becomes an inlined frame whose slots are all in the slot map (no
  object). `RecordSink::follows_nested` keeps that one nested activation on the recording
  dispatch; the recorder records its instructions and treats each `YIELD` as the consumer's
  step and the body's `RETURN` (or the deciding item) as the call's result.
- **Exits run the whole expression again.** Until the result, every snapshot is the state
  before the mark. The body only reads, and its iterator is the fresh one, so re-running from
  the mark in the interpreter is unobservable; partial state (a running sum, items already
  tested) never has to be rebuilt.
- **Fallback, not abort.** Anything else in the body gives the call back to `CALLG` with the
  generator made under the mark's snapshot, and moves the instruction's start past it so later
  rollbacks keep the object.

## Consequences

- deltablue ×1.3 → ×1.8; the trace is specialised to the number of items (other lengths exit at
  the iterator's guard and grow side traces from the mark).
- Only items whose test or sum needs no Python are recorded (bool, `None`, int; int or float
  sums). `tuple`, `list` and `str.join` (Nov 18) collect the items and build their result
  after the body, still under the mark's snapshot; `min` and `max` consumers of generator
  expressions still go through `CALLG`.
