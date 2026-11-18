# Byte-oriented I/O throughput

Where x2 stands against CPython 3.15.2 on byte-oriented work (bytes, bytearray, memoryview,
`io`, codecs, compression, hashing, zipfile, serialisation), what was fixed on Nov 18 and why
the rest is still slower. Owner of the measurements: IoPerf (`target/scratch/IoPerf/handover.md`),
second pass IoPerf2 (`target/scratch/IoPerf2/`, per-call tools there).

## How it was measured

Suite: `target/scratch/IoPerf/m/*.py`, 11 micros of about 0.3–2 s each under CPython, at
most 64 MB of data (`target/scratch/IoPerf/setup.py`). Each prints a checksum, compared with
CPython's (no micro prints a different one), and per-section times on stderr.
`target/scratch/IoPerf/run.py -n N -s label=BIN,flags… -- micro…` runs them on the Linux
x86-64 build box: wall time is the best of N runs, instructions are `instructions:u`, peak
RSS is `/usr/bin/time` `%M`.
Two runs at once on the shared data directory corrupt each other's `fileio.bin` (one shows up
as `WRONG`): give each run its own copy with `IOPERF_DATA=/tmp/<name>`.

## Second pass: every micro at or below ×1.5 in instructions (w49 → w62-linux)

`--jit=off --baseline=off` unless named; instructions × CPython (`instructions:u`, the steady
figure) and wall × CPython (best of 3, box load 70–100: ±0.3 between runs); w62-linux (frozen
07:22, the candidate pair's Linux build); w59 (07:02) for comparison. User and kernel cycles:
`target/scratch/IoPerf2/ukcyc.sh` (`perf stat` `cycles:u`/`cycles:k`/`page-faults`, best of 3).

| micro | instructions w49 → w59 → w62 | wall w49 → w62 | defaults w62 instr / wall | user cycles × CPython, w62 | page faults CPython → x2, w62 | peak RSS MB CPython / w29 / w59 / w62 |
|---|---|---|---|---|---|---|
| fileio | ×2.51 → 1.11 → 1.08 | ×2.76 → 1.24 | ×1.12 / ×1.31 | ×1.37 | 10.5k → 21.3k | 55 / 66 / 56 / 101 |
| bytesio | ×1.92 → 0.84 → 0.83 | ×2.03 → 1.65 | ×0.85 / ×1.97 | ×1.29 | 12.1k → 49.1k | 73 / 131 / 98 / 95 |
| ints_struct | ×1.77 → 0.91 → 0.90 | ×2.06 → 0.73 | ×0.91 / ×0.48 | ×1.03 | 56.1k → 24.0k | 62 / 80 / 60 / 60 |
| textio | ×2.12 → 1.02 → 0.96 | ×1.84 → 1.03 | ×0.97 / ×0.86 | ×1.03 | 22.8k → 78.5k | 218 / 365 / 161 / 261 |
| bytes_slice | ×1.58 → 0.83 → 0.77 | ×1.68 → 0.82 | ×0.78 / ×0.81 | ×1.01 | 3.1k → 15.6k | 59 / 144 / 128 / 161 |
| bytes_build | ×1.60 → 1.13 → 0.97 | ×1.67 → 1.78 | ×0.99 / ×2.28 | ×1.01 | 9.0k → 88.1k | 112 / 131 / 104 / 119 |
| bytes_search | ×1.41 → 1.23 → 1.19 | ×1.08 → 0.77 | ×1.19 / ×0.85 | ×0.98 | 43.1k → 49.7k | 102 / 154 / 158 / 133 |
| serial | ×1.20 → 1.20 → 1.03 | ×1.28 → 1.18 | ×1.03 / ×1.13 | ×0.94 | 65.7k → 74.8k | 149 / 251 / 148 / 216 |
| compress | ×0.99 → 0.98 → 0.97 | ×0.76 → 1.12 | ×0.97 / ×1.10 | ×0.94 | 4.1k → 96.5k | 47 / 94 / 65 / 88 |
| zipf | ×0.65 → 0.69 → 0.64 | ×0.96 → 0.86 | ×0.65 / ×0.88 | ×0.73 | 2.8k → 19.4k | 51 / 149 / 74 / 106 |
| mmapf | ×1.49 → 0.74 → 0.71 | ×1.27 → 0.76 | ×0.72 / ×0.74 | ×0.68 | 1.6k → 3.9k | 27 / 66 / 41 / 64 |

(w49 column: `target/scratch/IoPerf2/base49.txt`; the bytes_search, serial, compress, zipf and
mmapf "w49" entries are w48's, from the table below; w29 RSS from the first-pass table.) Per call, instructions against CPython's
for the same call (`percall.sh`, case minus the empty loop), w49 → w59-era builds: `f.read(16)`
1350 → 634 (CPython 501), `f.readline()` 1123 → 697 (464), `f.readinto(1 KiB)` 6338 → 576
(393), `f.write(1 KiB)` 5973 → 613 (397), `bio.read(16)` 761 → 643 (465), `bio.readline()` 839
→ 650 (434), `struct.pack('<IHQ', …)` 1904 → 1221 (1045), `struct.unpack` 2249 → 1105 (854),
`int.from_bytes(4 bytes)` 2222 → 1377 (984), `i.to_bytes(8)` 1475 → 677 (710), `mv[a:b]` 2586 →
1520 (911), `TextIOWrapper.readline()` 2395 → 1601 (1087), `TextIOWrapper.write(line)` 1149 →
1039 (595); module-scope `LOAD_NAME` of a global 240 → 84–117 (CPython 166), of a builtin 569
→ 126–186 (334), `STORE_NAME` 552 → 173–244 (275), at every `PYTHONHASHSEED` (it varied ×5
with the hash layout before).

What changed in the second pass:

- **Module-scope names** (`crates/vm/src/ops/access.rs`, `state.rs`): every micro's loops run
  at module scope, where `LOAD_NAME`/`STORE_NAME` were 33–60% of x2's instructions. Both
  handlers now resolve an exact-dict namespace inline: a per-interpreter name cache (256 slots,
  two ways) maps a name and a dict keys version (unique within a runtime, fixed key positions)
  to the entry index or to "absent", valid while the heap's collection count is the one
  recorded (no object died, so the name is the same object); else the first probe slot. The
  slow paths fill the cache on the second miss in the same dict, so a one-shot `exec`
  namespace never takes a keys version. A store overwrites in place only when no write
  barrier is due and the dict has no watchers; insertions, custom mappings, lazy-import values
  and keys that need Python equality keep the general path.
- **Buffered I/O** (`buffered.rs`, `file.rs`): the closed check of an exact `FileIO` raw reads
  its descriptor (CPython's `fast_closed_checks`) instead of a property and `truthy`;
  `read(n)` builds its result from the window, or as one result object filled from the window,
  whole blocks read straight into it and the tail (CPython's `_bufferedreader_read_generic`):
  no zero-filled block, no vector, no second copy; `readinto` pins its target once and reads
  large requests over an exact `FileIO` straight into it; `write` copies from the pinned
  source; buffer-only fast paths for `read`/`readline`/`__next__`/`readinto`/`write` when the
  lock is free and the raw is an exact `FileIO`.
- **BytesIO** (`memory.rs`): `read`/`readline`/`__next__` are one bounds check, one `memchr`
  and one bytes object from the backing store; a whole read from 0 returns the shared value;
  `write` of exact bytes/bytearray copies from the object without an export and without
  zero-filling the grown tail.
- **Text I/O** (`text/*`, `string.rs`, `bytes/codecs.rs`, `memory.rs`): the closed check reads
  the cached exact raw; a line inside the current Latin-1 chunk is one search and one
  substring; Latin-1/ASCII/UTF-8 writes are encoded inline into the pending bytes; UTF-8
  decoding is one validating, counting, widest-character pass plus one copy; encoding counts
  high bytes eight at a time; `StringIO` keeps one byte per character until a character above
  U+00FF arrives (its peak RSS was the textio excess).
- **struct and int** (`struct.rs`, `struct/codec.rs`, `int/methods.rs`): the module functions'
  format cache answers a repeat of the last format object without a dict probe; exact bytes are
  unpacked in place (no export, no view); integer fields of immediate ints pack and unpack
  without the general conversion; `pack` writes into the result's payload; `iter_unpack`'s
  iterator has a native step (`Type::iternext`); `int.from_bytes` of up to 16 bytes and
  `int.to_bytes` of a small int skip the arbitrary-precision path, and the byte-order argument
  is compared without building a Rust string. `len()` of exact bytes/bytearray no longer calls
  `__len__`.
- **Bytes and memoryview** (`bytes*.rs`, `buffer/indexing.rs`, `buffer.rs`): a memoryview
  creates its export counter only when exported, a plain small slice shares the parent's
  acquisition; `+`, `*`, `join`, `bytes(bytearray)`, `bytearray(bytes)` and `bytearray +=` copy
  once into storage that is not zero-filled first. `split`, `rsplit` and `splitlines` append
  each part to the result list as they find it (no span vector beside the list).

## First pass (w29 → w48)

"Before" is w29-linux (the last build before this work; best of 2, box load about 30);
"after" is w48-linux with `--jit=off --baseline=off`, and with `--jit=on --baseline=on`
(best of 5, box load 85: wall ratios move by ±0.3 between runs at that load; the
instruction ratio is the steadier figure). Each wall ratio divides by the CPython time of the same run,
so the two runs' loads cancel; the instruction ratio does not depend on the load.

| micro | CPython wall s | x2 before (w29) s, × CPython | x2 after (w48) s, × CPython | after, JIT on | instructions × CPython, before → after | peak RSS MB, CPython / before / after |
|---|---|---|---|---|---|---|
| bytes_slice | 0.337 | 0.532 (×1.83) | 0.584 (×1.73) | 0.575 (×1.71) | ×1.71 → ×1.59 | 59 / 144 / 130 |
| bytes_build | 0.497 | 1.856 (×5.21) | 0.813 (×1.64) | 0.782 (×1.57) | ×5.61 → ×1.60 | 112 / 131 / 128 |
| bytes_search | 0.714 | 0.770 (×1.32) | 0.772 (×1.08) | 0.748 (×1.05) | ×1.77 → ×1.41 | 102 / 154 / 163 |
| ints_struct | 0.737 | 1.416 (×2.32) | 1.415 (×1.92) | 1.479 (×2.01) | ×1.97 → ×1.76 | 62 / 80 / 72 |
| bytesio | 0.344 | 1.435 (×4.88) | 0.744 (×2.16) | 0.750 (×2.18) | ×3.89 → ×1.92 | 73 / 131 / 97 |
| fileio | 0.271 | 0.625 (×2.75) | 0.573 (×2.11) | 0.598 (×2.21) | ×2.92 → ×2.48 | 56 / 66 / 49 |
| textio | 1.382 | 4.936 (×5.25) | 2.364 (×1.71) | 3.535 (×2.56) | ×6.07 → ×2.11 | 220 / 365 / 363 |
| mmapf | 0.263 | 0.488 (×2.19) | 0.333 (×1.27) | 0.431 (×1.64) | ×2.35 → ×1.49 | 28 / 66 / 65 |
| compress | 2.229 | 2.035 (×1.42) | 1.705 (×0.76) | 1.527 (×0.69) | ×1.71 → ×0.99 | 44 / 94 / 92 |
| zipf | 0.679 | 0.650 (×1.21) | 0.655 (×0.96) | 0.651 (×0.96) | ×0.70 → ×0.65 | 50 / 149 / 136 |
| serial | 0.791 | 1.012 (×1.54) | 1.011 (×1.28) | 1.036 (×1.31) | ×1.32 → ×1.20 | 149 / 251 / 232 |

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
- **Pickle of large bytes**: `save_bytes` writes the payload from the object instead of a
  copy, and loading `BINBYTES` from an in-memory pickle copies once, into the result.
- **Buffered reads from an exact `FileIO`** fill the window with `read(2)` directly, without
  lending it to `raw.readinto` through a native object, a memoryview and a method call.
- **Line and run scans** go eight bytes at a time: the ASCII runs of UTF-8 decoding and
  encoding, and the newline search of `TextIOWrapper.readline`.
- **`BytesIO.__next__`** reads the next line directly, as CPython does (it called
  `readline` by name; a subclass's `readline` was wrongly consulted).

## Remaining gaps (w62)

Instructions: every micro at or below ×1.19 of CPython with the interpreter and with the
defaults. User cycles: at or below ×1.37 (fileio; bytesio ×1.29, the rest ×0.68–1.03). Wall
time on the loaded box (sibling load near 1.0, so wall ratios move by ±0.3 between runs) is
above ×1.5 for bytesio, bytes_build and some defaults columns, and that excess is kernel time:
x2 takes 2–24× CPython's page faults (bytes_build 9.0k → 88.1k, 187M → 789M kernel cycles;
compress 4.1k → 96.5k). Since w56 glibc's mmap threshold is fixed at 128 KiB
(`gc::scratch::fix_mmap_threshold`, for RSS), so every malloc'd buffer of 128 KiB or more is a
fresh mapping faulted in page by page, where CPython's dynamic threshold reuses warm heap
pages; and the collector's large-object cache keeps only 1 MiB of small mappings plus the
biggest freed one, trimmed at every sweep. The sections that show it are the megabyte ones:
16 MiB `b[i:]`/`ba[i:]`, `bytes(ba)`, `bytearray(b)`, `b'ab' * (8 << 20)`, `read(1 MiB)`, a
16 MiB `readall` (×2–7 in wall time each). GcMem is A/B-testing a higher fixed threshold and a
larger cache trimmed only at majors, with these page-fault counts in the A/B.

Peak RSS at or below w29 on 9 of 11 on w62; on w59 on 10 of 11. bytes_search was above w29 (158
MB on w59 against 154): `b.split()` of 8 MiB into 1.5 M parts kept a 16-byte span per part in
a growing vector beside the list (up to 48 MB during a reallocation); split, rsplit and
splitlines now append each part to the list as they find it: 133 MB on w62. Above w29 on w62:
fileio 101 MB (w29 66, w59 56) and bytes_slice 161 (w29 144, w59 128), both from the collector's
07:10 back-out of the major trigger for promoted large leaf objects (pulled while the json_encode
crash was hunted; it was not the cause): a promoted 16 MiB result waits for a heap-growth major
again. On w66: fileio 100, bytes_slice 143, bytes_search 165 (the split list now survives into
the next sections, 126 MB resident after `replace` against 58 on w62). GcMem re-lands the
trigger after an A/B (open TODO line). The A/B (one tree, without and with the trigger): bytes_search
165 → 157, fileio 100.5 → 54.6, bytes_slice 143 → 83, serial 215 → 165, textio 203 → 144, zipf
105 → 72 MB, at 0.5–14% more instructions (serial +14%, bytes_build +9%). Landed 08:20 with
the marked-heap term at 100% (A4/T3, one tree): fileio 99.6 → 54.8, bytes_slice 143 → 83,
serial 216 → 168, textio 202 → 182, zipf 104 → 74, mmapf 65 → 41, compress 83 → 65,
bytes_search 166 → 157, bytes_build 104 → 98 MB; instructions bytes_build +7.3%, zipf +6.8%,
serial +5.5%, bytes_slice/fileio +2.2%, textio +1.8%, mmapf +1.3%, ints_struct +1.1%, compress
+0.7%, bytes_search −0.9%, bytesio −1.8% (the extra majors). The 3 MB left on
bytes_search above w29 is size-class rounding: `b.split()`'s 1.5 M words of 3–10 bytes are 36–43
byte objects in 48-byte slots (16-byte classes; CPython's 8-byte steps put most in 40).

Defaults against the interpreter: the tier's method templates missed on immediate-int receivers
(`i.to_bytes`: fixed in w60, 965 → 622 instructions per call), and module loops were compiled
into the tier, where `LOAD_NAME`/`STORE_NAME` are generic steps (ints_struct +10% instructions;
fixed in w61 by judging a loop trip of compiled code by that loop's own verdict: +1.4%).
`int.from_bytes` through the type stays a generic step in the tier until the interpreter has a
plan for a classmethod looked up on a type (Interp3).

Still above ×1.5 inside the micros: `pickle` of a 16 MiB bytes and `array.tobytes`/`frombytes`
of megabytes (×3–8 in wall time: fresh pages and the collector's pacing of large objects,
GcMem's), and the `hexlify`/`hex`/`fromhex` byte loops. Per call, a native method call still
spends about 300 instructions in dispatch (`LOAD_METHOD_FUNC`, `CALL_METHOD_NATIVE`,
`native_method_cached`; Interp3). A memoryview slice is ×1.67 (one rooted view object per
slice), `iter_unpack`'s `__next__` is ×3.0 (tuple allocation and the iterator protocol), and a
small `b * 4` is ×3.6 (`number::binary_op` dispatch). Every minor collection costs about 300 K
instructions of fixed work (stack candidates, the interned-string report), which loops that make
64 KiB–1 MiB temporaries pay every ~2 MB (GcMem).

## First pass: still more than 1.5 × CPython on w48, and why

On w48 (instruction ratio in brackets):

- **fileio ×2.1 (×2.5)**: the buffered layer's per-call path in
  `crates/builtins/src/stdlib/io/buffered.rs`: `read`/`readinto`/`write` of 1 KiB ×2.2–5.3,
  `readline` loops ×2.3–2.8; `read(1 MiB)` zero-fills a block, reads into it, copies it into an
  output vector and copies that into the result (×8). The raw layer (`os.read`, `FileIO`) is
  at ×1.0–2.1.
- **bytesio ×2.2 (×1.9)**: per call `read(16)` and `readline` (×2.3–2.7): native call path and
  a fresh bytes object per call.
- **ints_struct ×1.9 (×1.8)**: one native call per item (`struct.pack`/`unpack`,
  `Struct.unpack_from`, `iter_unpack`'s `__next__`, `int.from_bytes`/`to_bytes`, ×2.2–3.0):
  bound-method lookup, argument binding and the result tuple; the buffer acquisition part
  was cut above.
- **textio ×1.7 (×2.1)**: per-line cost of `TextIOWrapper.readline` and `write` (×2.0–2.4 per
  line: lock, closed check through the buffer, the decoder's `decode` through a method call
  per chunk), UTF-8 decode/encode of non-ASCII text ×2.4, `StringIO` holds UCS-4 code points
  (×1.8).
- **bytes_slice ×1.7 (×1.6)** and **bytes_build ×1.6 (×1.6)**: per-slice cost of small
  slices (a memoryview slice builds a view object and an export, ×2.7), `bytearray += small`
  ×1.8, and `bytes(bytearray)`/`bytearray(bytes)` of megabytes on fresh pages (×3).

Sections still above ×1.5 inside micros that are under it overall: `hexlify`/`hex`/`fromhex`
(a byte loop each against CPython's word-at-a-time code), `hashlib.update` of 64-byte
memoryview slices (per call), `pickle` of a 16 MiB bytes (its result waits for a major
collection: below).

## Peak RSS

On w48, 10 of 11 micros are at or below w29: serial 251 → 232 MB, ints_struct 80 → 72, bytesio
131 → 97, fileio 66 → 49, bytes_slice 144 → 130, zipf 149 → 136. Above it:

- **bytes_search 154 → 163 MB.** It rose between w44 and w45 (155 → 175 MB), the window where
  the collector's keep-young cap (MemBase) landed; reported to MemBase.
- Along the way: serial and ints_struct rose when young large objects were first kept one
  more minor (w38 → w39; `struct.pack(*range(10**6))` peak committed 52.7 → 64.7 MB) and fell
  below w29 once that was capped at one nursery of large bytes per minor (w45). A 16 MiB pickle
  round trip still peaks at 263 MB against CPython's 81 MB: each result is alive at the
  collection its successor triggers, is promoted and waits for a major (collector item in
  `docs/memory-status.md`). The earlier bytes_search rise from w31 (154 → 172 MB) was the
  large-object cache counting a reused mapping by its new object's size; fixed.

## Effect on the benchmark kernels

Second pass: the name cache is the only change on a path every kernel runs (module-level code);
w56 → w58-linux, which adds it, the 20 kernels' interpreter instructions moved by −1.8% to
+0.2% (chaos +0.2%, list_comprehension −1.8%, generators −1.1%; the rest within ±0.7%).

First pass: the code changed here accounts for at most 0.24% of the instructions of any of the 20
`bench/` kernels on w48-linux (`perf record -e instructions:u`, summed share of every function
touched, `--jit=off --baseline=off`: json_encode 0.24%, the others 0.01% or less; on w42:
json_encode 0.18%, binary_trees 0.11%), so it cannot move a kernel by 0.3% even if it doubled.
The kernel deltas measured between same-profile builds in this window (w29 → w36 within ±0.4%
except json_encode −5.8%, richards −2.5%, chaos −1.2%, generators −0.8%; w36 → w42 up to ±4%)
come from the interpreter, JIT, json and collector changes built alongside.

## Start-up (w28 → w29, `-I -S -c pass`, +0.91 M instructions, callgrind)

+0.67 M in type readying (`slots::refresh_slot` → `mro::lookup`: the same 22,135 lookups, about
30 instructions more each after 56f5d3e's `#[inline]` hints on `dict::get_str`,
`str_entry_index`, `bucket` and `set_keys_version`); +0.26 M zeroed buffered-stream windows
(26d1a39; the windows are now allocated lazily); the `structseq::new_type` difference was call
attribution only (485 K vs 497 K).
