# 0086 — `zlib`, `_zstd` and `_dbm` over the system libz, libzstd and ndbm

Supersedes [ADR 0034](0034-native-zlib-compressed-bytes-differ.md).

## Context

- `zlib` was a pure-Rust DEFLATE (ADR 0034) because x2 then linked no C library. Its
  compressed bytes differed from CPython's, `Compress.compress()` buffered differently, and
  `ZLIB_VERSION` named an API level rather than a library. ADRs 0048, 0049 and 0077 have since
  linked libffi, libbzip2, liblzma and libsqlite3.
- `_zstd` (`compression.zstd`, new in 3.14) and `_dbm` (`dbm.ndbm`) were missing. CPython builds
  `_zstd` on libzstd 1.4.5 or later, and leaves it out when configure finds no libzstd. It builds
  `_dbm` on whatever `ndbm` interface configure finds. On macOS that is the C library's `ndbm`
  (Berkeley DB 1.85 hash files, `name.db`), which the oracle's `_dbm` uses too.
- The two ways to get these modules were a Rust port over the library (ADR 0049) or CPython's C
  file compiled against x2's C API (ADR 0082). All three modules are small, thread no Python
  objects through the library, and sit next to `_bz2`/`_lzma`, which follow ADR 0049.

## Decision

- **Pattern.** All three are Rust ports of CPython 3.15.2's sources over hand-written `extern
  "C"` declarations, as ADR 0049 does for `_bz2`/`_lzma`. They make the same library calls with
  the same flags, in the same order and on the same input chunks. They also keep the same
  argument conversions, messages, docstrings and output growth (`_BlocksOutputBuffer` block
  sizes, `stdlib/bz2.rs` `Output`).
  - `zlib` (`stdlib/zlib.rs`, `Modules/zlibmodule.c`) links `-lz`.
  - `_zstd` (`stdlib/zstd/`, `Modules/_zstd/*.c`, one Rust file per C file) links libzstd.
  - `_dbm` (`stdlib/dbm.rs`, `Modules/_dbmmodule.c`) calls the C library's `ndbm`.
- **zlib.**
  - Streams (`z_stream`) are boxed, because libz's state points back at them. libz checks the
    struct size passed to `deflateInit2_`/`inflateInit2_`.
  - `ZLIB_VERSION` and `ZLIB_RUNTIME_VERSION` both report `zlibVersion()`, since x2 compiles
    against no `zlib.h`. On macOS both are `1.2.12`, as in the oracle.
  - The DEFLATE encoder and decoder of ADR 0034 (`stdlib/zlib/`) are deleted.
- **libzstd.** `crates/builtins/build.rs` looks for the library in this order:
  `X2_ZSTD_LIB_DIR`, then `pkg-config --variable=libdir libzstd` when building for the host,
  then Homebrew's `/opt/homebrew/opt/zstd/lib` and `/usr/local/opt/zstd/lib` on macOS.
  - On macOS it prefers `libzstd.a`, so `x2` does not depend on the package manager's prefix at
    run time. The library must contain the target architecture (`lipo -archs`).
  - When a usable libzstd is found, the build links it and sets `cfg(x2_zstd)`, which compiles
    and registers `_zstd`.
  - Without one, `_zstd` is absent, as in a CPython built without libzstd. `import
    compression.zstd` then raises `ModuleNotFoundError`, and `zipfile`, `tarfile` and `shutil`
    run without Zstandard support.
- **Zstandard dictionaries.** A `ZstdDict` keeps its content and the `ZSTD_CDict`/`ZSTD_DDict`
  objects digested from it in an `Rc`. A compressor or decompressor that loaded the dictionary
  holds that `Rc` until its context is freed. Contexts point into the dictionary
  (`ZSTD_CCtx_refCDict`, `ZSTD_CCtx_refPrefix`), so they stay valid in whatever order the
  collector frees the objects. CPython gets the same guarantee from the reference count of
  `self->dict`.
- **`_dbm`** is built on macOS only, where `ndbm` is in libSystem. Other systems keep `ndbm` in
  a separate library with another `datum` layout (gdbm's `gdbm_compat`, Berkeley DB). They get
  no `_dbm`, as a CPython configured without an `ndbm` library. `_dbm.library` is `"GNU gdbm"`,
  the string CPython 3.15's `USE_NDBM` branch reports.

## Consequences

- `zlib.compress`, `compressobj` in every mode and the gzip/zip writers produce the oracle's
  bytes whenever both use the same libz, as on macOS. Corpus tests may print compressed bytes.
- Zstandard output is byte-identical to the oracle's when both use the same libzstd version.
  The oracle bundles 1.5.7; Homebrew's is 1.5.7 at the time of writing.
- An x86-64 build on an arm64 Mac finds no x86-64 libzstd in Homebrew's arm64 prefix. It ships
  without `_zstd` unless `X2_ZSTD_LIB_DIR` names one (the orchestrator's x86-64 builds use a
  self-built static libzstd 1.5.7). Corpus tests of `_zstd` fail on a build without it.
- `dbm.ndbm` files are interchangeable with the oracle's on macOS (same library, same `.db`
  format).
