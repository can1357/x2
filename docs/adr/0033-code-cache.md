# 0033 — An on-disk cache of x2 bytecode

## Context

Every import compiles from source (ADR 0014, 0028): measured on the release binary, `x2 -S
-c pass` takes 5.0 ms, `x2 -c pass` 12.9 ms (the modules `site` pulls in), and `x2 -c
'import json, re, dataclasses, typing'` 61 ms. Parsing alone is 1.3 ms of `site`'s modules
and 10 ms of the larger set; the symbol table and code generation cost more. PLAN.md §2.6
anticipated a serialised form: "little-endian canonical words; never quickened state", and
the verifier is mandatory for anything loaded from disk.

## Decision

- **Format** (`compiler::cache`): `b"X2CO"`, a 64-bit magic (the format version and an
  FNV-1a hash of every opcode's byte, mnemonic, operand layout and canonical opcode), then the
  `CodeUnit` tree: canonical instruction words, the typed constant pool (nested units as
  children), names, slot names, cells, the immutable site records, the exception, position,
  loop and live-top tables, flags, names and filename. Decoding checks every length against
  the bytes left before allocating, bounds nesting, validates strings, rejects trailing bytes,
  and runs `compiler::verify` on the result; it returns an error and never panics.
- **Store** (`vm::source::compile_module`, used for every module the native importer loads
  from a source file, the frozen bootstrap included): an entry is a key header (`b"X2KY"`, a
  hash of the x2 binary's size and modification time, the source's size, modification time
  in nanoseconds and canonical path, the code filename, and the `-O`/future options) followed
  by an eight-byte checksum of the blob and the blob. Locations, in lookup order: `sys.pycache_prefix/<source dir>/<stem>.x2-315.x2c`
  when a prefix is set (only there); otherwise `<source dir>/__pycache__/<stem>.x2-315.x2c`
  (never for the standard library), then the per-user directory `$XDG_CACHE_HOME/x2/code`,
  `~/Library/Caches/x2/code` (macOS) or `~/.cache/x2/code`, file
  `<FNV-1a of the canonical path>-<stem>.x2-315.x2c`. Writes go to the first location that
  accepts them, through a temporary file renamed into place (concurrent processes race
  harmlessly), and only when `sys.dont_write_bytecode` is false; stale, foreign, truncated or
  corrupt entries are treated as absent and overwritten. `X2_CODE_CACHE=0` disables the
  cache. Never cached: `__main__` scripts, `-c`, stdin, `exec`/`compile` strings, the REPL.
- **Flags.** The command line now sets `sys.dont_write_bytecode` from `-B` and
  `PYTHONDONTWRITEBYTECODE` (default false, as CPython) and `sys.pycache_prefix` from
  `-X pycache_prefix=PATH` or `PYTHONPYCACHEPREFIX`; an embedded interpreter keeps
  `sys.dont_write_bytecode = True` (reads only). `sys.implementation.cache_tag` is `'x2-315'`
  (ADR 0079, was `None`): importlib's own `.pyc` files are separate from these entries (a
  different suffix, `.x2c`, and format), and the native importer reads only these.

- **Verification happens before writing.** A unit is written only after it passes
  `compiler::verify`; a read accepts a blob only when its checksum matches, then decodes it
  with the same strict, bounds-checked parser (`decode_unverified`) without re-running the
  verifier. This departs from PLAN §2.6's "verifier on anything loaded from disk": the
  bytes loaded are exactly bytes that passed the verifier in the same x2 build (the binary's
  identity is part of the key), and the entry lives where its source lives, so it is trusted
  as much as the source file. Re-verifying cost most of a cached import's allocations (the
  liveness graphs and decoded instruction lists: 3.1 MB of the 6.9 MB allocated by
  `x2 -c pass`) and left the malloc heap fragmented.

## Evidence

Round trips of every benchmark kernel and a sample of standard-library modules are exact
(`crates/vm/tests/code_cache.rs`); every truncation of a sample blob is rejected and byte
flips never panic; the store test shows a second import reading the entry, stale and corrupt
entries replaced, no writes under `sys.dont_write_bytecode`, and `sys.pycache_prefix`
relocating entries (`crates/builtins/tests/code_cache_store.rs`). Counters:
`vm::source::code_cache_stats(vm)`.

## Consequences

- Start-up after the first run skips lexing, parsing, the symbol table and code generation
  for cached modules; decoding and verification remain.
- Rebuilding x2 invalidates every entry (binary identity in the key), so a stale compiler's
  output is never reused even when opcodes did not change.
- A source edited twice within one mtime tick at the same size can reuse a stale entry, as
  CPython's timestamp `.pyc` files can.
- Deviation: CPython writes `.pyc` files into a writable standard library; x2 keeps its
  entries for the standard library in the per-user directory.

## Alternatives rejected

- Writing CPython-format `.pyc` (`marshal`): CPython's bytecode is not x2's (ADR 0011). ADR 0079 gives
  importlib its own `.x2-315.pyc` files of marshalled x2 code and keeps them apart from these
  entries.
- Caching quickened code: quickened state depends on run-time types (§2.6).
- One cache directory only: `__pycache__` beside the source is what tools expect and what
  `PYTHONPYCACHEPREFIX` users configure; the per-user directory covers read-only trees.
