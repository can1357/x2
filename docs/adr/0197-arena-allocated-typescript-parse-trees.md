# 0197 — Arena-allocated TypeScript/JavaScript parse trees (`bumpalo`)

## Context

The project pre-approves a short list of external crates (a bigint crate behind our own `BigInt`,
`unicode-ident`, `unicode-normalization`, `libc`, `memchr`, a shortest-round-trip float-digit crate)
and requires an ADR for any other. `bumpalo` is outside that list, so this ADR is the sanction, and
it extends that list only for this crate and only for the JS/TS frontend.

The frontend row (parse + bytecode compile of the 13 PLB JavaScript programs, 29.4 KB, fresh worker
per file, best of three, matching `corpus/tools/micro.py`) measured **x2 1.16 ms against
`node --jitless` 0.32 ms** — 3.6× — and on the 148 KB synthetic files **6.45 ms (`big.js`, 1500 inner
functions) against 1.10 ms**, **6.70 ms (`flat.js`, no inner functions) against 2.01 ms**. Stage
shares of `vm::import::ts_loader_source_to_code` across 300 iterations of those 13 files:

| stage | share |
|---|---:|
| `ts::lexer` (`lex_jsx`) | 18.5% |
| `ts::parser` | 19.8% |
| `ts::scope::analyze` | 13.3% |
| `ts::codegen` + `compiler::emit` | 35.7% |
| `drop(Program)` + `drop(ScopeTable)` | 5.6% |
| `vm::code::load_owned` | 5.9% |

Cross-cutting, **26.7%** of all samples sit in `__rust_alloc`/`deallocate`/`libsystem_malloc`/
`grow_amortized`/drop glue, plus 6.3% self in `_platform_memmove`. The lexer alone heap-allocates a
`Box<str>` per identifier (3,316 across the 13 files) and a `String` per numeric literal.

## Decision

- **Add `bumpalo` as a workspace dependency**, used only by the JS/TS frontend.
- **Per-parse arena.** One arena per `ts::compile_module` call, owned by the parse result. AST nodes
  (and any token text that does not borrow the source) are allocated in it, so the tree is freed in
  one step instead of by recursive drops of thousands of small allocations.
- **Reused per thread.** A parse resets the arena when it ends; the thread keeps it (its newest
  chunk, at most 1 MiB) for its next parse, so a compile writes to resident pages instead of
  faulting in a fresh mapping (`ts::ParseScratch`). A fresh arena starts at 80 bytes per source
  byte, at least 128 KiB: its own mapping, touched only as far as parses reach. The compile runs
  outside `gc::scratch`, whose bump chunks never reuse freed blocks: every compile faulted in a
  fresh chunk, which the unit's long-lived blocks then pinned with all the temporaries.
- **The arena never escapes the parse.** No `Code` object, no cached `CodeUnit`, no VM value may
  retain a reference into it; lifetimes stay inside `crates/ts` (plus the one parse call site in
  `crates/vm/src/js_runtime/mock_module.rs`, which passes a local arena in and keeps nothing).
- **Identifiers borrow the source where they can** (`Cow`/interned index), owning storage only for
  escaped names, and numeric literals are parsed from their source slice without a scratch `String`.
- **Not a precedent.** Any further crate needs its own ADR; this one names exactly one crate and one
  use.

Alternative considered and rejected: threading a borrowed `'a` through `token`/`ast`/`parser`/
**`codegen`**, which was implemented, failed to converge (11 lifetime errors spilling into
`codegen/**`), and was reverted — the arena keeps the change local. A hand-rolled slab arena was also
considered; it would re-implement what `bumpalo` already does, with the same `unsafe` and more of it.

## Evidence

The stage and allocator shares above; `cargo test -p objects -p compiler -p ts` green before and after
the lexer work that preceded this ADR (`53fb945825`, `a6ff933072`). The change is falsified or
confirmed by the frontend row and the `big.js`/`flat.js` pair: the allocator/copy tax (26.7%) and the
recursive drop (5.6%) are the shares this addresses, so the row should move from 1.16 ms toward
~0.6 ms with nothing else changed. Python's frontend, its `Emitter` and its code cache must not
regress (`cargo test -p compiler`, the t0/t1 corpus tiers).
