# 0049 — `_bz2` and `_lzma` over the system libbzip2 and liblzma

## Context

x2 had no `_bz2` and no `_lzma`, so `import bz2` and `import lzma` failed, and with them
`tarfile`'s `bz2`/`xz` modes, `shutil.make_archive("bztar"/"xztar")`, `zipfile`'s BZIP2 and
LZMA methods and every library that probes for them (numpy skips five tests). CPython builds
both modules on the reference libraries: libbzip2 1.0.8 and liblzma (xz 5.x).

`zlib` is pure Rust in x2 (ADR 0034) because DEFLATE is small and an exact decoder plus a
valid encoder was enough. For these two formats the options were:

1. Pure Rust in the tree: a bzip2 encoder/decoder (BWT, MTF/RLE, Huffman, CRC) and an
   xz/LZMA/LZMA2 encoder/decoder with the delta and BCJ filters, the CRC32/CRC64/SHA-256
   checks, memory limits and the `.lzma` (alone) and raw containers. The LZMA encoder alone
   (match finders, optimal parsing, presets) is thousands of lines, and its output would
   differ from liblzma's.
2. Linking the system libraries, as `_ctypes` links libffi (ADR 0048). The macOS SDK ships
   `libbz2.tbd` (1.0.8, with `bzlib.h`) and `liblzma.tbd` (xz 5.4.3; no header). Both are in
   the dyld shared cache of every macOS release x2 supports. Linux distributions ship them
   as `libbz2` and `liblzma`.

## Decision

- `_bz2` (`stdlib/bz2.rs`) and `_lzma` (`stdlib/lzma.rs`) call libbzip2 and liblzma through
  hand-written `extern "C"` blocks (`#[link(name = "bz2")]`, `#[link(name = "lzma")]`). The
  declarations follow `bzlib.h` 1.0.8 and xz 5.4's `lzma.h` (`lzma_stream`,
  `lzma_options_lzma`/`_delta`/`_bcj`, `lzma_filter`), both ABI-stable since 1.0 and 5.0.
- The modules are line-by-line ports of CPython 3.15.2's `Modules/_bz2module.c` and
  `Modules/_lzmamodule.c`: the same library calls and flags (`LZMA_TELL_ANY_CHECK |
  LZMA_TELL_NO_CHECK`, the default allocator), the same filter-specifier parsing and
  messages, the same `BUF_ERROR` handling, `max_length` loop, `needs_input`, `eof`, `check`
  and `unused_data` rules, and the same unconsumed-input buffering. Output grows in the
  block sizes of CPython's `_BlocksOutputBuffer`.
- Streams (`bz_stream`, `lzma_stream`) are boxed so their addresses stay fixed: libbzip2's
  state points back at its stream. A stream is ended when its native object is collected.
- The types are not subclassable, as in CPython (no `Py_TPFLAGS_BASETYPE`).

## Consequences

bzip2 output is byte-identical to CPython's (both use libbzip2 1.0.8). xz output is
identical whenever the system liblzma and CPython's bundled one are the same version. Tests
therefore compare decompressed data and CPython-produced streams, not lzma bytes. Building
x2 needs the two libraries (present on macOS; `libbz2-dev`/`liblzma-dev` on Linux).
