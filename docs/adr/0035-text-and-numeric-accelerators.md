# 0035 — Text and numeric accelerators: `unicodedata`, `_json`, `_csv`, `cmath`, `_statistics`, `_queue`

## Context

The pinned stdlib imports several C accelerators that x2 did not provide: `unicodedata`
(hard dependency of `stringprep`, the `idna` codec and `_pyrepl`), `_csv` and `cmath` (no
fallback at all), and `_json`, `_statistics` and `_queue` (silent pure-Python fallbacks).
Results and messages must match CPython 3.14.6 byte for byte, including floating-point
results bit for bit.

## Decision

1. **One Unicode database.** `crates/unicode` keeps its single generated table set and gains
   what `unicodedata` needs: a quick-check byte in every shared record (records grow from 14
   to 15 bytes), the primary-composite table (`composition.bin`), and a second two-stage index
   for the `ucd_3_2_0` view whose 256-entry blocks share the block store and record table with
   the current index. The 3.2.0 answers, CPython's single-code-point 3.2.0 normalization
   corrections and the 3.2.0 numeric overrides are generated from the oracle's own
   `unicodedata.ucd_3_2_0`, so the view reproduces CPython's mixed-version quirks (current
   `digit` and combining classes in normalization, unassigned characters dropped). The
   normalization algorithm reproduces CPython's `nfd_nfkd`/`nfc_nfkc` loops exactly, including
   its blocked-character tracking. Cost: 129,096 bytes over the previous 1,298,075.
2. **Floating point follows CPython's compiled C, not its source text.** CPython is built by
   clang with `-ffp-contract=on`, which fuses `a*b + c` and `a*b - c` within one C expression
   (the left product when both operands are products). `cmath` and `_statistics` therefore use
   `f64::mul_add` exactly where clang fuses, and call the platform libm (`hypot`, `asinh`,
   `log1p`, …) instead of Rust's own implementations. This was established empirically:
   without fusion 15–35 % of `cmath` results on random inputs differ by one ulp; with this
   model 0 of 1.2 million differ.
3. **`_queue.SimpleQueue` blocking.** x2 has a single mutator thread, so nothing but a
   signal handler can satisfy a blocking `get`. A timed `get` polls in bounded sleeps and
   raises `Empty` at the deadline, as CPython does. An untimed blocking `get` on an empty queue
   raises `RuntimeError("blocking get would deadlock the single-threaded interpreter")` instead
   of hanging forever, the policy `_thread.lock.acquire` already follows.
   *Superseded by ADR 0088:* with OS threads a blocking `get` parks with the GIL released
   until a `put` wakes it or the deadline passes, as CPython does.
4. **`unicodedata._ucnhash_CAPI` is not exported.** The capsule carries C function pointers for
   CPython's own C code (`\N{...}` escapes and `namereplace`); x2 resolves both through the
   `unicode` crate, and no Python code reads the capsule.
5. **`_json.make_encoder` with a non-`str` indent** follows CPython for scalars and nested
   containers (`TypeError: can only concatenate str (not "int") to str`), but with a
   non-zero `_current_indent_level` any non-`str` indent raises
   `TypeError: '<type>' object can't be repeated`; CPython repeats a sequence indent and then
   fails differently (a `SystemError` for a list). The stdlib encoder always passes a `str`.

6. **`_pickle` is a direct port of the C accelerator**, not a wrapper over `pickle.py`: the
   C and Python picklers differ in output (memoization of `PickleBuffer`, frame boundaries,
   batch iteration) and the stdlib selects `_pickle` whenever it imports, so byte equality
   with CPython requires the C algorithm. Values reach the output only through the save
   functions' `Vec<u8>`; Python-visible state (memo, unpickler stack) lives in traced native
   payloads.

7. **`_locale` sets `LC_CTYPE` when it is created.** CPython calls
   `setlocale(LC_CTYPE, "")` during startup; x2's runtime never reads the C locale itself, so
   the call moves to the first creation of `_locale`, the earliest point Python code can
   observe it. Moving it into interpreter startup later changes nothing observable.
   **Superseded by ADR 0084:** C extensions observe the C locale, so `LC_CTYPE` is set when
   the interpreter starts, as in CPython.

## Evidence

- Table checksums over all 1,114,112 code points for every property of both views, every
  single-code-point normalization and `is_normalized` in all forms and both views, and 20,000
  generated combining sequences, are produced by `crates/unicode/generate.py` from the oracle
  and checked by the crate tests. A Python prototype of the composition loop matched the
  oracle on all code points, all of `NormalizationTest.txt` and 100,000 random sequences
  before the Rust port.
- `cmath` and `_statistics` digests in `crates/builtins/tests/stdlib_{cmath,statistics}.rs`
  hash `float.hex` of every result over special-value and generated grids.
- `_json` and `_csv` matrices compare digests of the oracle's outputs over option/dialect
  matrices; their edge-case programs compare every error message and decoder position.
- `_pickle`: `crates/builtins/tests/stdlib_pickle.rs` compares 1,429 oracle results: `dumps`
  bytes for 82 objects over protocols 0-5, round trips, ~80 malformed or legacy streams under
  three encodings, error messages and notes, hooks, memo proxies, file reads with and without
  `peek`, write chunking, out-of-band buffers and the extension registry.
- `_locale`: `crates/builtins/tests/stdlib_locale.rs` compares 95 oracle results across `C`,
  UTF-8, ISO-8859-1 and KOI8-R locales and mixed categories.
