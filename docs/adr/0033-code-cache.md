# 0033 — An on-disk cache of x2 bytecode

> **Superseded in part by [ADR 0079](0079-marshal-code-objects-and-cache-tag.md):** the cache tag and the code-object format follow ADR 0079.
> The Python store below remains importlib-compatible. File-compiled JS/TS uses the
> [relocatable content store in ADR 0195](0195-cheaper-code-cache-lookup-and-fresh-unit-loading.md#jsts-files-content-objects-and-a-path-index), not a path-specific `.pyc`.

## Context

Every import compiles from source (ADR 0014, 0028): measured on the release binary, `x2 -S
-c pass` takes 5.0 ms, `x2 -c pass` 12.9 ms (the modules `site` pulls in), and `x2 -c
'import json, re, dataclasses, typing'` 61 ms. Parsing alone is 1.3 ms of `site`'s modules
and 10 ms of the larger set; the symbol table and code generation cost more. The bytecode design
anticipated a serialised form: "little-endian canonical words; never quickened state", and
the verifier is mandatory for anything loaded from disk.

## Decision

- **Format** (`compiler::cache`): `b"X2CO"`, a 64-bit magic (the format version and an
  FNV-1a hash of every opcode's byte, mnemonic, operand layout and canonical opcode), then the
  `CodeUnit` tree: canonical instruction words, the typed constant pool (nested units as
  children), names, slot names, cells, the immutable site records, the exception, position,
  loop and live-top tables, flags, names and filename. Since format 3 (Nov 18) a blob holds
  one string table (each distinct name and string constant once, with its kind and whether
  the runtime interns it) and fixed-size little-endian table records, so the runtime builds
  code objects from the blob in place (`compiler::cache::Blob`, `vm::code::load_blob`)
  without an intermediate `CodeUnit`. Decoding checks every length against
  the bytes left before allocating, bounds nesting, validates strings, rejects trailing bytes,
  and runs `compiler::verify` on the result; it returns an error and never panics.
  Format 4 stores source positions as seven-byte relative runs when every row fits, else
  keeps the twenty-byte records. Retained blobs index each unit by only its byte offset
  and first child's index; the table spans are reconstructed when a unit is used.
  Format 13 stores what preparing a unit used to compute from its instructions
  (`compiler::StepSites`: whether it has `IADDVK`/`ISUBVK`, the span of its numeric
  `JS_BINOP` sites) and pads the narrow position runs to eight bytes, the in-memory
  record: a first call copies the instruction words and positions in one move each and
  decodes nothing.
- **Store** (`vm::source::compile_module`, used for every module the native importer loads
  from a source file, the frozen bootstrap included): an entry is a standard `.pyc` file named
  as `importlib.util.cache_from_source` names it (as PyPy does: `pip uninstall`, `compileall`,
  `py_compile` and `source_from_cache` know only that layout). Its header is x2's magic number
  (ADR 0079), flags `0`, the source's 32-bit modification time and size; its body the module's
  code as `marshal` writes it (`b'C'`, kind `0`, `i32` length, the blob), followed by a trailer
  `marshal.loads` ignores: a key (`b"X2KY"`, the bytecode format magic
  `compiler::cache::magic()`, the source's size, modification time in nanoseconds and canonical path, the code
  filename, and the `-O`/future options) and an eight-byte checksum of the blob. Locations, in
  lookup order: `sys.pycache_prefix/<source dir>/<stem>.x2-315.pyc` when a prefix is set
  (only there); otherwise `<source dir>/__pycache__/<stem>.x2-315.pyc` (`.opt-N` under `-O`;
  never for the standard library), then the per-user directory `$XDG_CACHE_HOME/x2/code`,
  `~/Library/Caches/x2/code` (macOS) or `~/.cache/x2/code`, subdirectory `<format magic in
  hex>`, file `<FNV-1a of the canonical path>-<stem>.x2-315.pyc`. Writes go to the first
  location that accepts them, through a temporary file renamed into place (concurrent
  processes race harmlessly), and only when `sys.dont_write_bytecode` is false, except a
  standard-library entry in the per-user directory, which is written regardless (CPython's
  `-B` never keeps it from the `.pyc` files its installer compiled for the standard library,
  and x2 cannot write those beside the sources); stale, foreign, truncated or
  corrupt entries are treated as absent and overwritten. A file without x2's trailer
  (`py_compile`, `compileall`, pip's install-time compilation) is used when its timestamp
  header matches the source and its code names the same file, decoded with the verifier.
  `X2_CODE_CACHE=0` disables the cache. Never cached: `__main__` scripts, `-c`, stdin,
  `exec`/`compile` strings, the REPL. Files of the former `.x2-315.x2c` layout are ignored.
- **Flags.** The command line now sets `sys.dont_write_bytecode` from `-B` and
  `PYTHONDONTWRITEBYTECODE` (default false, as CPython) and `sys.pycache_prefix` from
  `-X pycache_prefix=PATH` or `PYTHONPYCACHEPREFIX`; an embedded interpreter keeps
  `sys.dont_write_bytecode = True` (reads, and writes only standard-library entries). `sys.implementation.cache_tag` is `'x2-315'`
  (ADR 0079, was `None`); importlib and the native importer share the files.

- **Verification happens before writing.** A unit is written only after it passes
  `compiler::verify`; a read of a file x2 wrote accepts a blob only when its trailer matches, then decodes it
  with the same strict, bounds-checked parser (`Blob::new`, which `decode_unverified` uses) without re-running the
  verifier. This departs from the bytecode design's "verifier on anything loaded from disk": the
  bytes loaded are exactly bytes that passed the verifier of an x2 build with the same bytecode
  format (the format magic is part of the key; `FORMAT_VERSION` is bumped when code generation
  or a verifier rule changes), and the entry lives where its source lives, so it is trusted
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
- Every x2 build with the same bytecode format shares entries (the key holds the format magic,
  not the build): alternating binaries do not rewrite each other's files. A build with another
  opcode table or `FORMAT_VERSION` has another magic: its `__pycache__` entries are misses and
  are rewritten, as CPython rewrites `.pyc` files of another magic, while its per-user entries
  live in their own format subdirectory, so builds of different formats used side by side
  (checkouts, the release binary beside a test build) do not evict each other's standard
  library. When a format's subdirectory is created, other formats' subdirectories (and files
  of the former flat layout) not written for 30 days are removed. The magic also folds in a build-time hash
  of the sources that decide the emitted bytecode (`crates/compiler/build.rs`: the `src` trees
  of `compiler`, `frontend`, `abi` and `unicode`), so any edit there invalidates every entry,
  while builds that differ only elsewhere (objects, vm, jit, native modules) share them.
  `FORMAT_VERSION` remains for deliberate bumps.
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
