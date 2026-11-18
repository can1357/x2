# Byte-oriented I/O throughput

Where x2 stands against CPython 3.15.2 on byte-oriented work (bytes, bytearray, memoryview,
`io`, codecs, compression, hashing, zipfile, serialisation), what was fixed on Nov 18 and why
the rest is still slower. Owner of the measurements: IoPerf (`target/scratch/IoPerf/handover.md`).

## How it was measured

Suite: `target/scratch/IoPerf/m/*.py`, 11 micros of about 0.3–2 s each under CPython, at
most 64 MB of data (`target/scratch/IoPerf/setup.py`). Each prints a checksum, compared with
CPython's (no micro prints a different one), and per-section times on stderr.
`target/scratch/IoPerf/run.py -n N -s label=BIN,flags… -- micro…` runs them on the Linux
x86-64 build box: wall time is the best of N runs, instructions are `instructions:u`, peak
RSS is `/usr/bin/time` `%M`.

"Before" is w29-linux (the last build before this work; best of 2, box load about 30);
"after" is w42-linux with `--jit=off --baseline=off`, and with `--jit=on --baseline=on`
(best of 5, box load 70–100). Each wall ratio divides by the CPython time of the same run,
so the two runs' loads cancel; the instruction ratio does not depend on the load.

| micro | CPython wall s | x2 before (w29) wall s, × CPython | x2 after (w42) wall s, × CPython | after, JIT on | instructions ×CPython before → after | peak RSS MB CPython / before / after |
|---|---|---|---|---|---|---|
| bytes_slice | 0.382 | 0.532 (×1.83) | 0.602 (×1.58) | 0.610 (×1.60) | ×1.71 → ×1.58 | 59 / 144 / 114 |
| bytes_build | 0.454 | 1.856 (×5.21) | 0.672 (×1.48) | 0.687 (×1.51) | ×5.61 → ×1.51 | 112 / 131 / 100 |
| bytes_search | 0.715 | 0.770 (×1.32) | 0.801 (×1.12) | 0.738 (×1.03) | ×1.77 → ×1.38 | 102 / 154 / 149 |
| ints_struct | 0.770 | 1.416 (×2.32) | 1.608 (×2.09) | 1.906 (×2.48) | ×1.97 → ×1.76 | 62 / 80 / 83 |
| bytesio | 0.633 | 1.435 (×4.88) | 0.774 (×1.22) | 0.816 (×1.29) | ×3.89 → ×1.94 | 73 / 131 / 100 |
| fileio | 0.281 | 0.625 (×2.75) | 0.636 (×2.26) | 0.606 (×2.16) | ×2.92 → ×2.50 | 55 / 66 / 59 |
| textio | 1.276 | 4.936 (×5.25) | 2.450 (×1.92) | 2.739 (×2.15) | ×6.07 → ×2.56 | 220 / 365 / 363 |
| mmapf | 0.305 | 0.488 (×2.19) | 0.398 (×1.30) | 0.315 (×1.03) | ×2.35 → ×1.49 | 28 / 66 / 42 |
| compress | 1.809 | 2.035 (×1.42) | 1.756 (×0.97) | 1.858 (×1.03) | ×1.71 → ×0.98 | 43 / 94 / 77 |
| zipf | 0.962 | 0.650 (×1.21) | 0.744 (×0.77) | 0.656 (×0.68) | ×0.70 → ×0.63 | 50 / 149 / 118 |
| serial | 0.834 | 1.012 (×1.54) | 1.233 (×1.48) | 1.162 (×1.39) | ×1.32 → ×1.20 | 148 / 251 / 304 |

## What changed

- **Large objects reuse freed mappings** (`crates/gc/src/large.rs`, contract `gc.md`):
  before, every large bytes object mapped fresh pages and freed ones were unmapped (a
  `s = s + b'..'` loop made 18,868 mmaps in 20,000 iterations, a 1 MiB read loop spent most of
  its time in page faults). Freed mappings are cached (64 entries: 4 MiB of mappings up to
  1 MiB plus the biggest larger one), the oldest give way to new frees, a reused mapping is
  cut to the request and only the bytes its previous object touched are zeroed; the cache is
  trimmed to 1 MiB at every sweep, before every fresh mapping and on every external
  allocation. The `s = s + b'..'` loop: 0.75 s → 0.19 s, 2,230 mmaps (CPython 0.04 s).
- **Large temporaries are no longer promoted at their first collection** (MemBase, same
  window): majors in that loop 121 → 1.
- **`memoryview.release()` no longer runs a full collection** when another view shares the
  export of a native exporter: every `BufferedReader.readinto()` into a buffer larger than the
  window did one (661 majors for 30 file reads; that loop 0.47 s → 0.06 s).
- **`b * n` and `bytearray *= n`** fill by doubling copies instead of one copy per unit
  (×27 → ×1.6).
- **Text I/O**: `TextIOWrapper` keeps the decoded chunk as a `str` and an offset (was a
  `Vec<u32>` rebuilt into a string on every read), `readline` scans the chunk's code units;
  UTF-8 decodes through `str::from_utf8` with the result's width classified from lead bytes and
  ASCII runs copied whole, Latin-1 decodes directly; the UTF-8 encoder sizes its output once
  and copies ASCII runs; `IncrementalNewlineDecoder` passes text without CR through after one
  byte search.
- **Hashing and checksums**: SHA-256 uses SHA-NI on x86-64 and the Armv8 SHA-2 instructions
  (2 GB/s on the arm64 build), `binascii.crc32` uses libz's CRC instead of a byte table.
- **Byte loops**: `bytes.fromhex` (table lookup, no branch per digit), `hex()`,
  `translate` (256-entry tables), base64 decoding (four symbols at a time), `mmap.find` (the
  `bytes.find` searcher).
- **Buffer acquisition** (`crates/objects/src/buffer.rs`): a bytes-like export stores its
  format as a static string and one-dimensional shape and strides inline, and a guard links its
  roots in one allocation (was five allocations per `buffer::get`); `HeldExport` keeps a single
  root inline.
- **Reads straight into the result**: `FileIO.read(n)` and `os.read` read into the payload of
  the bytes object they return (`bytes::from_filled`), not into a `Vec` copied afterwards.
- **`BytesIO.__next__`** reads the next line directly, as CPython does (it called
  `readline` by name; a subclass's `readline` was wrongly consulted).

## Still more than 1.5 × CPython, and why

- **ints_struct (×2.1)**: every section is one native call per item: `struct.pack`/`unpack`,
  `Struct.unpack_from`, `iter_unpack`'s `__next__`, `int.from_bytes`/`to_bytes`, each ×2.2–3.0.
  The cost is the call path (bound-method lookup, argument binding, the result tuple), not
  the byte work; the buffer acquisition part was cut above. Interpreter call overhead.
- **fileio (×2.3)**: the buffered layer, `crates/builtins/src/stdlib/io/buffered.rs` (another
  session's rewrite was in flight): per call `read`/`readinto`/`write` of 1 KiB ×2.2–5.3,
  `readline` loops ×2.3–2.8; `read(1 MiB)` ×8.4 builds each result by copying from the window
  into a fresh 1 MiB object that the next collection frees. The raw layer (`os.read`, FileIO)
  is at ×1.0–2.1.
- **textio (×1.9 wall, ×2.6 instructions)**: per-line cost of `TextIOWrapper.readline` and
  `write` (×2.0–2.4 per line: lock, closed check through the buffer, decoder call through
  `call_method`), UTF-8 decode/encode of non-ASCII text ×2.4 (CPython uses SIMD-assisted
  ASCII scanning), `StringIO` keeps UCS-4 code points (×1.8).
- **bytes_slice (×1.6)**: per-slice cost of small `bytes`/`bytearray`/`memoryview` slices
  (×1.7–2.7: a memoryview slice builds a view object and an export per slice).

Sections still above ×1.5 inside micros that are under it overall: `bytes(bytearray)`
and `bytearray(bytes)` of megabytes (fresh pages), `hexlify`/`hex`/`fromhex` (×4.8: a
byte loop each against CPython's word-at-a-time code), `hashlib.update` of 64-byte memoryview
slices (×6: per-call), `pickle.dumps/loads` of a 16 MiB bytes (×4.4: the pickler's output buffer
grows by doubling and is copied).

## Peak RSS

Equal or lower than before on 9 of 11 micros (bytes_slice 144 → 114 MB, bytes_build 131 → 100,
bytesio 131 → 100, zipf 149 → 118). Two rose, neither through the code above:

- **ints_struct 80 → 83 MB, serial 251 → 304 MB.** Bisected over the frozen builds: serial
  285 MB (w36) → 289 (w38) → 304 (w39) → 312 (w42), ints_struct's `struct.pack(*range(10**6))`
  section 67 → 78 MB (peak committed 52.7 → 64.7 MB) between w38 and w39: the build where the
  collector started keeping young large objects one more minor (MemBase, told), plus the
  json/pickle changes of a48ca93/76cf652 (w35 → w36: the pickler now maps 18 MiB output
  buffers for a 16 MiB bytes).
- The earlier bytes_search rise (154 → 172 MB from w31) was the large-object cache counting
  a reused mapping by its new object's size while up to twice that stayed resident; fixed
  (149 MB).

## Effect on the benchmark kernels

The code changed here accounts for at most 0.18% of the instructions of any of the 20
`bench/` kernels on w42-linux (`perf record -e instructions:u` share of every function
touched: json_encode 0.18%, binary_trees 0.11%, all others ≤ 0.09%), so it cannot move a
kernel by 0.3%. Measured kernel deltas between same-profile builds in this window (w29 → w36:
every kernel within ±0.4% except json_encode −5.8%, richards −2.5%, chaos −1.2%, generators
−0.8%; w36 → w42 up to ±4%) come from the interpreter, JIT, json and collector changes made
in the same builds.

## Start-up (w28 → w29, `-I -S -c pass`, +0.91 M instructions, callgrind)

+0.67 M in type readying (`slots::refresh_slot` → `mro::lookup`: the same 22,135 lookups, about
30 instructions more each after 56f5d3e's `#[inline]` hints on `dict::get_str`,
`str_entry_index`, `bucket` and `set_keys_version`); +0.26 M zeroed buffered-stream windows
(26d1a39; the windows are now allocated lazily); the `structseq::new_type` difference was call
attribution only (485 K vs 497 K).
