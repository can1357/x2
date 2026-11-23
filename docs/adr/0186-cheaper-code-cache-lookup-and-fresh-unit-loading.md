# 0186 — Cheaper code-cache lookup and direct loading of fresh units

## Context

ADR 0033's code cache keys an entry by the source's canonical path, size and modification time.
Each load ran `stat` on the source, `fs::canonicalize` on it (one `getattrlist`/`lstat` per path
component on macOS and Linux), a full `fs::read` of every candidate `.pyc` before checking its
header, then on a miss opened and read the source a second time. A miss encoded the fresh unit as a
cache blob and decoded that blob again to load it, even when nothing was written. The JS/TS
compiler (`ts::compile_module`, `ts::dynamic`) also ran the full bytecode verifier on every unit in
release builds, which Python's compiler only does in debug builds.

Profiles of the JS micro programs' compiles (x2 `--jit=off`, 28 programs, warm loop) showed a
compile with a stale `.pyc` at 74 µs, 60% of it in file-system calls (`open` 34%, `canonicalize`
12.5%), and a cache hit at 34 µs, 90% of it in file-system calls. Of the compile proper, the
verifier took 7.8%, encode + decode 7.7%.

## Decision

- **One open of the source.** `compile_cached` opens the source once; its `fstat` keys the entry and
  a miss reads it from the same descriptor, sized by that `fstat`. A source that cannot be opened
  can still match an entry by `stat`, as importlib's `get_code` allows.
- **Canonical directory per thread.** The key's canonical path is the source's directory
  canonicalized once per thread (memoized by its absolute path) joined with the file's own name.
  The file's own symbolic link is not resolved: such a source is keyed by the link, which only
  changes the entry's name. A directory link retargeted while the process runs keeps its first
  resolution, which again only names entries; size and mtime still come from the opened file.
- **Header and key first.** A lookup reads an entry's 16-byte header, marshal marker and the
  trailer key before the blob; a stale entry costs those reads, not its body. Lookup still moves on
  to the next location after a stale entry, which holds what a write could not put in the first.
- **No round trip.** `compile_module` and the JS/TS loaders return the loaded code. A miss that
  writes nothing loads its unit with `code::load_owned`; a written unit is encoded once and loaded
  from that blob, like a hit. `eval`/`Function` code and the `ast` path of `compile()` load their
  owned units directly too.
- **Verification where units persist.** Release builds verify a fresh unit only before the cache
  writes it (once) and at build time for embedded blobs (`build_tslib.rs` now decodes with the
  verifier, as `build.rs` does). Debug builds keep verifying every TS/JS unit in
  `ts::compile_module`, as Python's `driver::compile` does.

## Evidence

Measured on the JS micro programs before this change (warm loop, per compile): stale entry
74 µs (36 µs with `X2_CODE_CACHE=0`), hit 34 µs; samply attributes the difference to `open`,
`getattrlist`/`readlink` (realpath) and `stat`. The verifier and the encode/decode round trip
were 7.8% and 7.7% of compiling a 236 KB file (`/tmp/fe/big.js`, 20 copies of the 28 programs).
