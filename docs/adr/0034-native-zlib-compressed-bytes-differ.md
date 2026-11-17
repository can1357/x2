# 0034 — Native `zlib`: compressed bytes may differ from zlib's

*Superseded by [ADR 0086](0086-zlib-zstd-dbm-over-system-libraries.md): `zlib` is a port of
CPython's module over the system libz and its output is libz's.*

## Context

`zlib`, `gzip`, `zipfile`, `tarfile` (gz), `shutil.make_archive`, `zipimport` and
`importlib.metadata` need CPython's `zlib` module. x2 adds no crates and links no C
library, so DEFLATE is implemented in safe Rust (`crates/builtins/src/stdlib/zlib/`).

## Decision

- Decompression is complete and exact: stored, fixed and dynamic blocks; raw, zlib, gzip
  and auto-detected containers by `wbits`; header, dictionary-id, CRC-32/Adler-32 and
  length checks; every malformed stream fails with zlib's message (`Error -3 while
  decompressing data: invalid distance too far back`, ...). Input may arrive in pieces of
  any size.
- Compression produces valid DEFLATE with real compression (hash-chain LZ77 with zlib's
  per-level search parameters, lazy matching from level 4, and per block the cheapest of
  stored, fixed and dynamic Huffman coding), honours strategies, preset dictionaries and the
  flush modes. Its bytes are **not** byte-identical to zlib's: `zlib.compress(data)` may
  return different bytes (and a different length) than CPython for the same input.
- `ZLIB_VERSION` and `ZLIB_RUNTIME_VERSION` report `1.3.1`, the zlib API level implemented.

## Evidence

Byte-identical output would mean reproducing zlib's exact match-finder, lazy evaluation,
block-splitting heuristics and Huffman tie-breaking, which no program can rely on across
zlib versions either (CPython's output changes with the zlib it links). Everything that
interoperates — decompressing, checksums, gzip/zip containers, `decompressobj` streaming
state, `unused_data`, `unconsumed_tail`, `eof` — is identical.

## Consequences

- Programs that print compressed bytes or their lengths differ from CPython; corpus tests
  must compare decompressed data, not compressed bytes.
- `Compress.compress()` may buffer input and return `b""` where zlib returns partial output;
  the concatenation of all outputs is a valid stream.
