# 0037 — Code objects: one block for the tables, cache arrays on first execution

## Context

`x2 -c pass` loads about 350 code objects. Each load made about fifteen separate allocations
(canonical words, execution copy, slot names, cells, exception table, live tops, positions,
loops, hot counters, the K block, five cache arrays) plus temporary vectors, and the cache
arrays were the largest live share (146 KB at start-up, 254 KB more churned). The malloc
zone ended 65 % fragmented. Most of the code objects a program loads never run: importing
`site` and eight common modules under CPython 3.14.6 loads 2,049 code objects and executes
421. Gate 8 needs peak RSS at or below CPython's on every kernel.

## Decision

- A code object's tables live in one exact-size block allocated at load (`code::build_block`):
  the K block, the canonical words, the execution copy, the position, exception, cell,
  slot-name, loop and live-top tables, the hot loop slots and immutable **site descriptors**
  (the name of each attribute and global site, each call site's `KwNames` constant, each
  iterator site's purpose, the number of subscript sites). `Table` fields are views into it.
- The five cache arrays are created in a second exact-size block the first time the code
  runs (`code::materialise`). Until then, word 0 of the execution copy holds
  `code::LAZY_ENTRY` (0xef, the top of the reserved `J*` range, never an `Op`) instead of
  `ENTER`; every dispatch table's reserved-byte entry materialises the code, restores
  `ENTER` and runs it. Every way into code starts at word 0 (calls, `ENTRY` and continuation
  frames, a generator's first resume), so the hook is the only one; tracing materialises
  before its per-instruction hook, the recorder skips the lazy byte.
- Readers that need site information before execution use the descriptors (`co_names`,
  `code.replace` validation, `_x2`), and `Code::site_state` reports cold records for code
  that has not run.

## Consequences

- Two allocations per executed code object, one per code object that never runs; no
  temporary vectors at load.
- The first execution of each code object pays one extra dispatch and the allocation; after
  it the entry is `ENTER` and the hot path is unchanged.
- A failed materialisation raises `MemoryError` at word 0 of the callee's frame (the frame is
  popped) and leaves the code callable.
- 0xef is no longer free for a `J*` form.
