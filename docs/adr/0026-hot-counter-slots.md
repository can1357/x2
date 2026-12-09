# 0026 — Hot counters addressed by header address; two more K-block header words

## Context

Every code object reserves `loops[]` (loop-header PCs) and `hot[]` (`u16` counters), and
`docs/contracts/jit-room.md` item 4 makes `ENTER` and backward branches the only hot-counting
points. The original layout of `hot[]` was `hot[0]` for function entry and `hot[1 + i]` for `loops[i]`.

JIT readiness requires ticking a counter on every taken backward jump in the fast handlers, for ≤ 2 % on
the benchmark suite. With the original layout a jump must find `i` such that `loops[i]` is its
target: a binary search on every back edge. LuaJIT avoids the search with one global table of
64 counters hashed by PC (`hotcount[(pc >> 2) & 63]`), accepting collisions.

## Decision

- The function-entry counter is a `u16` field of the K block header, so `ENTER`'s tick is one
  16-bit load/subtract/store off `KBASE` (one dependent load fewer than a table slot; `fib`
  measured 6 % slower with the entry counter in `hot[0]`).
- `hot[]` is `P` **loop slots**, `P` a power of two. The
  header at execution-copy address `pc` counts in slot `(pc.addr() >> 2) & (P - 1)`. At load,
  `hot::loop_slots` picks the smallest `P >= max(1, loops.len())` under which the code's
  header offsets are distinct modulo `P`, so counters stay exact per header (no collisions,
  unlike LuaJIT) and `P` is bounded by the code length.
- The K block header gains `kbase[-7]` (`hot`: the first loop slot) and `kbase[-8]`
  (`hot_mask = P - 1` in the low half, the entry counter in bits 32..48). `kbase[-6] .. kbase[-1]` keep their
  meaning; `KBLOCK_HEADER_WORDS` is 8.
- A back edge's tick (`slow::poll_after!`) is folded into the D5 poll test: one branch tests
  `poll != 0 | counter tripped`, and both are served by the same out-of-line continuation
  (`slow::POLL_AFTER` → `hot::service`).

## Consequences

- The tick is two loads from the K-block header's cache line, an `and`, and a 16-bit
  load/subtract/store, with no new branch and no call ([contracts/jit.md](../contracts/jit.md)
  §2).
- `Code::loop_counter(offset)` replaces `hot[1 + i]` and `Code::entry_counter()` replaces
  `hot[0]` for readers (the recorder, tests).
- A code object with many loops whose offsets collide modulo small powers of two gets a larger
  table (at most one `u16` per code word); typical code has `P = next_power_of_two(loops)`.
