# Python standard library in Rust: roadmap

Goal: no Python program spends measurable time in standard-library plumbing, cold or warm. The
means is the one `_x2_http` already uses behind `http.client` and `http.server`
(`crates/builtins/src/stdlib/http.rs`): the library's Python source stays the definition of
behavior, and Rust answers the common case. The yardstick is
[Programming Language Benchmarks](https://programming-language-benchmarks.vercel.app) (PLB, run as
`cargo x plb-place`) first, then how much ordinary Python code uses a module. The JavaScript
library (`lib/ts/node`, `lib/ts/internal` over `crates/vm/src/js_runtime`) has the same layering and
the same bottlenecks; each phase lists its JavaScript counterpart.

Everything below was measured on `bd765cbe41` (Apple M4 Max, macOS arm64), x2 with its defaults,
against CPython 3.13 (the version PLB runs). x2's library is CPython 3.15.2's `Lib/` plus the
modules x2 owns in `lib/` (`crates/vm/src/import/owned.rs`).

## What the measurements say

**Output was a measurement artifact.** The shell that produced the first numbers exports
`PYTHONUNBUFFERED=1`, which makes `sys.stdout` write through: one `write(2)` per `write()` call,
in x2 and CPython alike. The timing tools now remove it from the programs they time.

| 60-character line into a pipe | x2 | CPython 3.13 |
|---|---|---|
| `print(s)` | 88 ns | 177 ns |
| `sys.stdout.write(s + '\n')` | 69 ns | 82 ns |
| `print(i, s, sep='\t')` | 160 ns | 284 ns |
| `print(s)` with `PYTHONUNBUFFERED=1` or `-u` | 1.0–1.1 µs (2 writes) | 1.0 µs |
| `print(i, s, sep='\t')`, the same | 2.1–2.2 µs (4 writes) | 1.9 µs |
| `os.write(1, line)` | 0.52–0.57 µs | 0.41–0.57 µs |

fasta/1 takes 36.9 ms, not 77.5 ms; its 41,667 `print` calls cost about 3.7 ms.

**CPython's C modules are already native.** Of the 95 C modules of CPython 3.15 on macOS, 91 are
Rust in x2 with every public name present; `_decimal`, `_elementtree`, `_ssl` and `_zoneinfo` are
CPython's C through `crates/capi`. `_datetime` is the exception hiding among the 91: it is
`_pydatetime`'s source compiled as a builtin. So "the stdlib in Rust" is four different jobs:

1. **Cold code.** Importing and first calls of Python library code.
2. **Calls into natives from compiled code.** Most natives are invisible to the JIT.
3. **Native bodies slower than CPython's C.**
4. **Hot pure-Python modules** that need a native answer for their common case.

**1. Cold code is the largest PLB cost.** Import self time (`-X importtime`, best of 3); x2's
empty start (`site`) is 2.3–2.8 ms of each figure, CPython's 5.0–5.3 ms here.

| Imports | x2 | modules | CPython 3.13 | Program |
|---|---|---|---|---|
| `random, json, concurrent.futures, urllib.request, http.server, threading, io` | 33.4 ms | 161 | 35.0 ms | http-server (153.5 ms) |
| `asyncio` | 28.0 ms | 150 | 51.6 ms | coro-prime-sieve (39.8 ms) |
| `multiprocessing`, then `Pool(1)` under `fork` | 19.3 ms | 146 | | knucleotide (82.2 ms), spectral-norm (234.6 ms) |
| `re` | 5.2 ms | 36 | 7.8 ms | regex-redux (51.0 ms) |
| `json, codecs, hashlib` | 3.5 ms | 27 | 16.4 ms | json-serde (27.0 ms) |
| `logging` | 12.4 ms | 82 | 11.3 ms | |
| `unittest` | 16.3 ms | 106 | 21.2 ms | |
| `os, sys, re, json, collections, functools, itertools, typing, dataclasses, enum, pathlib, subprocess, logging, argparse, datetime` | 21.0 ms | 109 | 27.4 ms | |

Where the http-server set's time goes:

- Loading code from the cache: 4.7 ms for 110 modules (43 µs each).
- Running module bodies: the rest. 446 class statements take 5.6 ms (32 of them enums;
  `EnumType.__new__` alone had 3.8 ms of samples), 32 regular expressions compiled at import take
  2.0 ms, `html.entities` 3.7 ms, `_ssl` 2.9 ms, `_datetime` 2.7 ms.
- With CPython 3.15's own switch `-X lazy_imports=all` the http-server program loads 106 modules
  instead of 167, coro-prime-sieve 109 instead of 144, and a `Pool` program 77 instead of 144.
  A one-request http-server run took 56 ms instead of 75 ms on a loaded machine.
- Modules pulled in for paths the program never takes: `logging` (8.5 ms with what it imports,
  `traceback` 5.8 ms of that), `ssl` (4.1 ms), `html` (4.3 ms), `tempfile` (2.5 ms), `shutil`
  (2.0 ms).

First calls cost two to six times CPython's, and some far more:

| First call (µs) | x2 first | x2 warm | CPython first | CPython warm |
|---|---|---|---|---|
| `urllib.parse.urlsplit` | 31.7 | 0.10 | 11.3 | 0.07 |
| `json.dumps` of a small dict | 24.9 | 0.53 | 8.9 | 1.05 |
| `email.parser.Parser().parsestr` (4 headers) | 262 | 9.5 | 67.7 | 7.8 |
| `http.client.parse_headers` | 67.9 | 2.2 | 35.0 | 9.7 |
| `re.compile`, 23 distinct patterns, each | 151 | 26 | 27 | 22 |
| `textwrap.wrap` | 9,799 | 12.7 | 38.6 | 18.3 |
| `datetime.now().isoformat()` | 115 | 6.0 | 10.5 | 0.72 |
| executing `html/entities.py`'s code object | 3,290 | 110 | 190 | 150 |

`textwrap.wrap`'s first call is the first match of `wordsep_re`: 8.3 ms, then 13 µs. A simple
pattern's second match costs 20.6 µs after a 3.9 µs first one. Both are the regex engine
(`crates/regex`) preparing a faster tier.

**2. Natives from compiled code.** One loop iteration making one call; the empty loop is 0.2 ns
in x2 and 6.7 ns in CPython:

| How the trace reaches the native | Example | x2 | CPython 3.13 |
|---|---|---|---|
| IR (`MethodDef::intrinsic`) | `len`, `math.sqrt`, `str.startswith`, `list.append`, `dict.get` | 0.2–0.5 ns | 10–20 ns |
| Trace body, direct (`trace_native_direct`) | `os.getpid`, `bisect` on ints, `array` items | 4–11 ns | 17–57 ns |
| Read-only helper (`CALLL`) | `bisect` on floats | 6 ns | 36 ns |
| Generic step (`CALLG`) | `math.gcd` (also `heapq.heappush`, `struct.pack`, `codecs.encode`) | 13–16 ns | 21 ns |
| No trace: the recorder gives up with `mostly fallback` | `operator.index`, `os.fspath`, `time.perf_counter` | 6.5–16 ns | 11–30 ns |

A generic step costs 13–16 ns in a trace, more than a native call in a loop that was never
traced (6.5 ns for `operator.index`): the backend writes every snapshot slot back, publishes
`th.pc`/`th.base` and reloads everything afterwards. A loop whose body is mostly such steps is
not compiled at all. Of 136 library kernels (one loop per library operation; P0 item 2 commits
them), 35 ended with no trace for that reason and 31 have `CALLG` in a trace.
Across the 136, x2 is slower than CPython in 74, by more than 1.5× in 26.

**3 and 4. Slow bodies and hot Python modules.** x2 time ÷ CPython 3.13 time, warm:

| Operation | × CPython | Kind |
|---|---|---|
| `datetime + timedelta` (1,858 ns against 24) | 77 | Python `_pydatetime` |
| `timedelta + timedelta` | 23 | the same |
| `datetime.now()` (3.1 µs against 0.34) | 9.2 | the same |
| `Decimal` multiply and add | 5.2 | C through `capi` |
| `binascii.hexlify` (98 ns against 23) | 4.3 | native body |
| `itertools.permutations`, `product`, per item | 2.7–3.4 | native body, no trace |
| `posix._path_normpath` (197 ns against 62) | 3.2 | native body |
| `math.gcd` + `comb` + `isclose` | 2.9 | `CALLG` |
| `zlib.crc32` of 8 bytes | 2.9 | native body |
| `queue.SimpleQueue` put and get | 2.9 | native body |
| `deque.append` and `popleft` | 2.3 | trace body, slow |
| `isinstance(x, numbers.Number)`, ABCs | 1.8–2.3 | Python `ABCMeta` over `_abc` |
| `codecs.encode`/`decode` | 2.0–2.2 | `CALLG` |
| `operator.attrgetter`, `methodcaller` calls | 2.2 | no trace |
| `typing.List[int]`, `Optional[str]` | 2.1 | `CALLG` |
| `os.environ.get` | 1.9 | Python `_Environ` |
| `bisect.insort` | 1.7 | `CALLG` |
| `functools.lru_cache` hit | 1.6 | no trace |
| `Struct.pack` and `unpack` | 1.6 | no trace |
| `csv` write and read, `Counter.update` | 1.6 | mixed |
| `pickle.loads` of a small dict | 1.4 | no trace |
| `open`, `read(64)`, `close` | 1.3 | native path |
| f-string with a float format spec | 1.3 | helper per field |
| `TextIOWrapper.write`, line iteration, `re.split`, `re.findall`, `re.sub` | 1.2–1.3 | no trace |

Already ahead of CPython warm, so no native rewrite is planned: `os.path.join` (0.51),
`json.dumps`/`loads` (0.47–0.49), `pickle.dumps` (0.56; 0.09 for 2,000 floats), `heapq` (0.49),
`bisect` (0.17–0.19), `threading.Lock` (0.36), `logging` below its level (0.20),
`http.client.parse_headers` (0.19), `dataclasses`, `enum` lookups, `urlsplit`, `argparse`,
`textwrap`, `fractions`, `random`. Their cost is the cold start above.

**The HTTP benchmark, per request.** Python http-server makes 500 requests from a 20-thread pool,
each on a new connection: 153.5 ms, of which a one-request run is 64 ms. Per request (VM
sampler, serial clients, 4,000 requests; time blocked in a system call is charged to its caller):

| Per request | µs |
|---|---|
| `socket.getaddrinfo('localhost', port)` (macOS resolver; 104 µs in CPython too) | 70–110 |
| `connect`: `::1` is refused first, then `127.0.0.1` | 37–45 |
| `sendall` and the blocking `recv` | 21 + 21 |
| Client Python: `http/client.py` 11, `urllib/request.py` 8, `urllib/parse.py` 4, `socket.py` wrappers 11 | 34 |
| Server: `socket.py` 5, `socketserver.py` 4 (2.7 of it `sendall`), `http/server.py` 3 | 12 |

So library Python is at most 45 µs of a 200 µs request, about 20 ms of the run; imports are
another 30 ms. Name resolution and connection set-up are the same system calls CPython makes and
are not library code; the GIL hand-off between the 21 threads belongs to HANDOFF's T6.

**Pools.** `Pool()` under `fork`: the imports it triggers are 19.3 ms; each worker costs about
1 ms (`Pool(16)` 26.9 ms against `Pool(1)` 12.1 ms); `terminate` and `join` 2.4 ms.

**JavaScript.** `console.log` and `process.stdout.write` make one `write(2)` per call into a pipe or
file in x2, bun and node alike (0.5–0.9 µs per line). x2 against bun, per operation:

| Operation | x2 ÷ bun |
|---|---|
| `new URL(...).searchParams.get` | 6.0 |
| `crypto.createHash('md5').update(s).digest('hex')` | 5.5 |
| `Buffer.from(s).toString('base64')` | 4.4 |
| `TextDecoder.decode(TextEncoder.encode(s))` | 3.7 |
| `console.log('%d: %s', i, s)` | 2.3 |
| `fs.existsSync` + `fs.statSync` | 2.2 |
| `util.format` + `util.inspect` | 2.0 |
| `fs.writeFileSync` of 60 bytes | 1.7 |
| `path.join` + `path.basename` | 1.7 |
| `fs.readFileSync` of 61 KiB as UTF-8 | 1.5 |
| `JSON.stringify`, `JSON.parse` | 1.1–1.2 |
| `EventEmitter.emit` | 0.4 |

## Rules

- **The Python source is the reference.** A module that is Python in CPython stays a Python
  module in x2, with its functions and classes defined in Python. Rust enters as a *leaf*: one
  private native (`_x2_<module>.<name>`) called from inside the public Python function, which
  either returns the complete answer or declines having consumed and changed nothing; the
  function then runs the original code. `buffered_fields` in `http.rs` is the model: it finds
  the blank line before it allocates, and a partial window replays the Python read loop.
- **Errors come from the reference.** A leaf declines on any input for which the reference
  would raise or warn. The exception's type, message, `__context__`, traceback frames and the
  warning's category, text and `stacklevel` attribution are then the original's by construction.
- **Exact types only.** A leaf takes exact `str`, `bytes`, `int`, `float`, `list`, `tuple`,
  `dict` and the exact library class it was written for. A subclass, an instance attribute that
  shadows a method, or a class with its own `__getattribute__`/`__setattr__` takes the reference
  path (`lib/http/server.py` checks exactly this).
- **Monkeypatching keeps working.** Every module global and class attribute a leaf bypasses is
  compared by identity with the binding captured at import (`_read_headers is
  _standard_read_headers` in `lib/http/client.py`). `mock.patch('os.stat')` must still reach
  `os.path.exists`. In a trace the comparison is a guard under the module dict's watcher, not a
  load.
- **Nothing public moves.** `__module__`, `__qualname__`, `__name__`, `__doc__`,
  `__text_signature__`, `__all__`, `dir()`, `inspect.signature`, `inspect.getsource`,
  `help()`, `__code__`, `__defaults__` and `__wrapped__` are what CPython 3.15.2 shows. An owned
  module adds only names that start with `_x2_` or `_standard_`. A module that x2 owns keeps the
  upstream file's `__file__` and source lines where it can: `lib/http/server.py` executes the
  upstream code and patches after it, and new owned modules do the same unless they must change
  the middle of a function.
- **Native types keep CPython's shape.** A type that is C in CPython and Rust in x2 is
  subclassable where CPython's is, raises the same layout conflicts, pickles to the same bytes
  (`__reduce_ex__` for every protocol, `copy`, `copyreg`), compares, hashes and prints the
  same, and keeps its C API (`PyDateTime_CAPI`, `_socket.CAPI`, the `PyDateTime_*` type objects).
- **Order of effects.** Audit events (`sys.audit`), `__str__`/`__repr__`/`__eq__`/`__hash__`
  calls on user objects, descriptor calls, and writes to a user-visible sink happen in the
  reference's order or the leaf declines. Blocking system calls release the GIL and retry on
  `EINTR` as `docs/contracts/builtins.md` ("GIL releases in native modules") requires; long
  native loops poll for signals.
- **Every native is JIT-visible.** A native ships with an intrinsic, a `NativeSig`, a trace
  body or a leaf declaration (P2), or with a one-line reason it cannot have one (it runs Python,
  inspects frames, or blocks). The same rule as `docs/roadmap/bun-compat.md`, applied to Python.
- **The library still runs without the leaves.** `-X x2_leaves=off` (P0) makes every `_x2_*`
  import fail, and each owned module binds its leaves to `None` then, as `lib/http/client.py`
  does. Tests run both ways and must print the same.
- **Generalize.** A leaf for one member of a family (one writer class, one iterator, one
  codec) is done for the family, and the JavaScript counterpart is listed and done with it.

## How the JIT sees native code

- **Intrinsic** (`MethodDef::as_intrinsic`, `objects::typeobj::Intrinsic`): the recorder lowers
  the call to IR. For operations that are a few machine instructions on exact types.
- **Typed call** (`MethodDef::with_sig`, `objects::NativeSig`, ADR 0184; `#[native]` functions
  declared `pure` get one, ADR 0201): unboxed arguments, declared effects (`PURE`, `READS`,
  `WRITES`, `ALLOCATES`, `THROWS`, `CALLBACKS`). Pure and read-only calls take part in CSE and
  hoisting. A wrong effect set is a miscompile.
- **Trace body** (`MethodDef::with_trace`, optionally `with_probe`): a non-reentrant boxed
  body called without the write-back. `None` means "declined, nothing happened" and the trace
  leaves through its snapshot. `_x2_http.header_line`, `print`, `StringIO.write`,
  `deque.append`, `re.Pattern.match` use it.
- **Generic step** (`CALLG`): everything else.

What makes a call cheap in a trace: no snapshot write-back, no `pc` publication unless it
allocates or raises, no reload of values the call cannot have changed, and effects precise
enough that guards and loads move across it. A leaf's Python wrapper costs nothing warm: it is
inlined as a frame, and its `is _standard_…` checks become guards on module-dict watchers.

What the JIT cannot fix: PLB programs run for tens of milliseconds, and library code that runs
500 times never reaches a trace (http-server has 0% of its samples in compiled code). There the
interpreter runs the wrapper, so a leaf must cover the whole public call, not one step of it.

## Testing

- **CPython's own tests.** `Lib/test` of the 3.15.2 source tarball, each module in both modes
  (defaults and `--jit=off --baseline=off`) against the oracle, compared by normalized test ID.
  `docs/cpython-tests-status.md` has the Nov 18 result for 439 invocations. Modules of this plan
  with open differences there: `test_io` 28 (and a timeout in
  `CMiscIOTest.test_daemon_threads_shutdown_stderr_deadlock`), `test_ordered_dict` 9,
  `test_strptime` 7, `test_functools` 5, `test_pickle` 4, `test_os` 3, `test_format` 2,
  `test_decimal` 2, `test_collections` 1, `test_struct` 1, `test_email` 1, `test_datetime` 1;
  timeouts in `test_httpservers`, `test_threading`, `test_logging` (defaults only) and
  `test_multiprocessing_*`. Clean there: `test_print`, `test_posixpath`, `test_genericpath`,
  `test_site`, `test_json`, `test_re`, `test_bisect`, `test_heapq`, `test_itertools`,
  `test_operator`, `test_deque`, `test_defaultdict`, `test_httplib`, `test_urllib`,
  `test_urllib2`, `test_urlparse`, `test_socket`, `test_socketserver`, `test_selectors`,
  `test_concurrent_futures`, `test_queue`, `test_binascii`, `test_zlib`, `test_codecs`,
  `test_base64`, `test_enum`, `test_abc`, `test_textwrap`, `test_string`, `test_time`. A unit
  may not add a difference to its modules.
- **Corpus.** `cargo x corpus t6`: oracle-blessed programs per module (`corpus/t6/io_open`,
  `json_mod`, `py315_re`, `py315_datetime`, `bisect`, `heapq`, `itertools`, `functools`,
  `collections`, `struct_mod`, `operator`, `string`, `socket_mod`, `select_mod`,
  `threading_mod`, `multiprocessing_mod`, `binascii_mod`, `zlib_mod`, `base64_mod`, …). Each unit
  adds cases for the inputs on which its leaf declines: subclasses, patched helpers, invalid
  input, boundary sizes.
- **Leaf against reference.** Every corpus case and fixture of an owned module runs with
  `-X x2_leaves=off` too; the outputs must match byte for byte.
- **Tiers.** `crates/cli/tests/jit_*.rs`: the new native appears in the trace as declared
  (`jit_trace_shapes.rs`, `jit_typed_calls.rs`), and results agree under
  `--jit=off --baseline=off`, `--baseline=always`, the defaults with `--jit-hotloop=50`,
  `--jit-stress` and `--deopt-stress`.
- **Rust unit tests** in the module's file for the leaf's boundaries.
- **Speed.** A `bench/micro` row per unit (P0), with the acceptance figure in the unit.

## P0 — Gates

1. **Timed programs get a clean environment.** Done with `cb548372df`: `bench.timing_env()`
   drops `PYTHONUNBUFFERED` and the other variables that change what is timed.
2. **Library rows in the micro table.**
   - Files: `bench/micro/stdlib_<family>.py` (the 136 kernels grouped by family, one printed
     checksum each), `bench/micro/import_<set>.py` (the import sets of the first table, timed
     cold with `cargo x micro --fast --metric=cpu`), the `.js` counterparts for the JavaScript
     table, `corpus/tools/micro.py` if a row needs a fresh process per run.
   - Accept: the rows reproduce the tables above within 15%.
3. **A versioned runner for CPython's suite.** The sweep's harness lived in `target/scratch/`
   and was lost with `target/`.
   - Files: `corpus/tools/cpython_suite.py`, `xtask/src/main.rs` (`cargo x cpython-suite
     test_re test_io …`), `corpus/cpython_suite/<module>.remainder`.
   - Design: fetch `Lib/test` at the pin through `corpus_cache`; run each module under the
     oracle and x2 in both modes; compare normalized IDs; fail on a difference that is not in
     the module's remainder file.
   - Accept: reproduces the counts listed under "Testing".
4. **`-X x2_leaves=off`.**
   - Files: `crates/cli/src/main.rs` (option), `crates/builtins/src/stdlib.rs` (the `_x2_*`
     accelerator modules refuse to import), `corpus/tools/run.py` (a second pass for owned
     modules), `docs/contracts/builtins.md`.
   - Accept: `http.client`, `http.server`, `email.parser` and `json` pass their corpus cases
     and CPython tests both ways.

## P1 — Cold library code

Serves http-server (30 ms of imports), coro-prime-sieve (25 ms), knucleotide and spectral-norm
(17–19 ms each), and every start (`site`, 2 ms; owned by HANDOFF's T1).

1. **First execution of constant-heavy code.**
   - Today: `html/entities.py` takes 3.29 ms on its first execution and 0.11 ms on the second;
     CPython 0.19 ms. A 2,231-entry dict display compiled from a string runs in 0.09 ms, so the
     display itself is not the cost; the cause is not established.
   - Files: wherever a profile of the first execution points; expected in the code loader
     (`crates/vm/src/import.rs`, the code cache of ADR 0033/0195) or constant materialization.
   - Accept: first execution ≤ 0.4 ms; importing the http-server set drops by 3 ms.
   - JavaScript: the same check for a module with thousands of string literals.
   - Effort S–M; risk low.
2. **Regular expressions: native compiler, cheap first match.**
   - Today: `re.compile` runs CPython's `re._parser` and `re._compiler` in Python and hands a
     code list to `_sre`: 151 µs per pattern cold (CPython 27 µs), 26 µs warm. The first match
     of a pattern can cost milliseconds (`textwrap`: 8.3 ms).
   - Design: `_sre.compile_source(pattern, flags)` parses Python's syntax in Rust and builds
     the engine program and `groupindex` directly. `re._compile` in an owned `re/__init__.py`
     calls it when `_compiler.compile` is the standard one and `re.DEBUG` is not set. It
     declines for any pattern the Python parser would reject or warn about, so `PatternError`
     (`msg`, `pos`, `lineno`, `colno`) and the `FutureWarning`/`DeprecationWarning` cases stay
     the parser's. `re._parser` and `re._compiler` stay importable and unchanged for programs
     that use them directly. In `crates/regex`: the first matches of a pattern run in the
     portable tier without building per-pattern Unicode tables; a faster tier is prepared only
     after the pattern has scanned enough input to pay for it.
   - Files: `crates/builtins/src/stdlib/sre.rs`, `sre/`, `crates/regex`, new `lib/re/__init__.py`
     with its entry in `crates/vm/src/import/owned.rs`.
   - Visible: `Pattern.pattern`, `flags` (including the implied `re.UNICODE`), `groups`,
     `groupindex`, pickling by `(pattern, flags)`, the cache size and eviction order of
     `re._cache`.
   - Tests: `test_re` (clean today), `corpus/t6/py315_re`, a differential test that compiles
     every pattern of `Lib/` both ways and compares matches on generated inputs.
   - Accept: 23 cold compiles ≤ 0.3 ms (3.47 ms today, CPython 0.63 ms); `textwrap.wrap` first
     call ≤ 100 µs; second match of a simple pattern ≤ 1 µs (20.6 µs); http-server set −2 ms.
   - JavaScript: `new RegExp` and first `exec` share `crates/regex`'s tier policy; add the row.
   - Effort L; risk medium (syntax corner cases; the differential test is the guard).
3. **First calls of Python functions.**
   - Today: two to four times CPython (table above). Where the time goes is not established.
   - Design: profile `urlsplit`, `parsestr` and `json.dumps` first calls
     (`cargo x profile --what=steps`), then fix the largest fixed costs.
   - Accept: each first-call row ≤ 1.2× CPython's.
   - Effort M; risk low. Engine work, listed here because every leaf's Python wrapper pays it.
4. **Library modules import only what they use at import.** *Needs the user's decision.*
   - Design, one of two. x2 has PEP 810 (`crates/vm/src/import/lazy.rs`, `-X lazy_imports`,
     `sys.set_lazy_imports_filter`), and CPython 3.15.2's own `Lib/` already writes
     `lazy import` in 37 places (`lazy import _colorize` in `http/server.py`).
     - *Narrow:* in owned copies, more dependencies used only on rare paths become
       `lazy import`: `logging` in `concurrent.futures._base`; `html`, `mimetypes`, `shutil`,
       `datetime` and `email.utils` in `http.server`; `hashlib` and `tempfile` in
       `urllib.request`; `datetime` in `email.utils`; `traceback` in `multiprocessing.pool`;
       `subprocess` and `traceback` in `asyncio.base_events`. `ssl` is probed inside `try` in
       `http.client`, `urllib.request` and `asyncio.base_events`, which stays eager; deferring
       its 4.1 ms means probing for `_ssl` without importing `ssl`, a separate change.
     - *Broad:* by default, a module-level `import` written in a standard-library module is
       lazy, as under `-X lazy_imports=all` with a filter that accepts only library importers.
       PEP 810 keeps imports inside `try`, `with`, functions and classes eager, so
       `try: import ssl` behaves as today. No library file changes; user modules are untouched.
   - Visible: `'logging' in sys.modules` is false after `import concurrent.futures` until first
     use; the module's own import errors and side effects move to first use; `vars(module)`
     shows the lazy object. CPython 3.15 gives the same behavior to a whole program under
     `-X lazy_imports=all`.
   - Accept: the http-server program loads ≤ 110 modules (167) and its one-request run drops
     by 15 ms; the `Pool` program loads ≤ 80 (144). The narrow list's modules cost about 20 ms
     of the http-server set's 33.4 ms, shared dependencies included.
   - Effort M; risk medium (programs that rely on a transitive import).
5. **Library images.** Depends on T1's start-up snapshot (`local://startup.md`).
   - Design: the state a library module has after its body ran (classes, functions, dicts,
     compiled patterns) is built ahead of time and mapped at import, keyed like the code cache
     by the source digest and the x2 build. A module qualifies when its body is a function of
     the platform only. What a body reads from the process is replayed at load:
     `os.environ` lookups, `register_at_fork` and `atexit` registrations, locks, the hash seed
     (dict indexes are rebuilt for the process's seed). A module that does anything else, or a
     start with `X2_STDLIB`, audit hooks, tracing or a patched `builtins.__build_class__`, runs
     its body as today.
   - Visible: nothing, if the conditions hold; `sys.modules` order and contents are the
     reference's because the same imports are replayed.
   - Tests: every imaged module compared attribute by attribute (type, `repr`, `__dict__`
     keys in order, identity relations between its objects) with the same module executed from
     source; `test_importlib`, `test_import`, `cargo x import-probe`.
   - Accept: http-server set ≤ 5 ms, `asyncio` ≤ 4 ms, `Pool()` chain ≤ 3 ms, `logging` ≤ 2 ms.
   - Effort XL; risk high. It replaces item 4 without its visible change and makes items 1 and
     2 matter only for user code.

**Expected on PLB** from items 1, 2 and 4: http-server −15 to −20 ms (61 of its 167 modules are
never used), coro-prime-sieve −5 to −10 ms (35 of 144), knucleotide and spectral-norm −3 to
−10 ms each (67 of 144). These ranges come from module counts and one loaded-machine timing;
re-measure on a quiet machine before choosing between the narrow and the broad design. With
item 5: −28, −24, −16 and −16 ms.

## P2 — Natives called from compiled code

The JIT files of this phase (`crates/jit/src/record/`, `crates/jit/src/helpers/`) have other
owners while HANDOFF's T3–T5 are open; schedule it after them.

1. **Leaf declarations.**
   - Design: `MethodDef::as_leaf()` states that the boxed body runs no Python, inspects no
     frame and does not release the GIL. The recorder then calls the body itself through the
     `trace_native_direct` path, publishing `pc` only if the definition allocates or raises,
     and such a call no longer counts toward `mostly fallback`. This replaces the closure
     `http.rs` writes by hand (`.with_trace(|rt, _, args, names| …header_line(rt, …))`), which
     moves to the declaration.
   - Files: `crates/objects/src/typeobj.rs`, `crates/jit/src/record/calls.rs`,
     `crates/jit/src/record/calls/emit.rs`, `crates/jit/src/helpers/natives.rs`, the baseline
     tier's call path, `docs/contracts/jit.md` (call shapes), `docs/contracts/jit-ir.md`, an ADR.
   - Tests: `jit_trace_shapes.rs` per declared native; a leaf that raises, one that allocates
     under GC pressure, one whose argument guard fails mid-loop.
   - Accept: loops over `zlib.crc32`, `binascii.hexlify`, `Struct.pack`, `operator.index`,
     `os.fspath`, `time.perf_counter` are compiled; call overhead ≤ 5 ns (13–16 ns for `CALLG`).
   - Effort M; risk medium (a wrong declaration is a miscompile).
2. **Declare the existing natives, by family, in order of use.** One commit per family; each
   native gets an intrinsic, a sig, a leaf declaration or a reason.

   | Family | Files | Today |
   |---|---|---|
   | `time`, `posix` without blocking calls (`fspath`, `getpid`, `_path_*`) | `stdlib/time.rs`, `stdlib/posix/` | no trace |
   | `math` beyond the IR set (`gcd`, `comb`, `isclose`, `fsum`, …), `_operator` | `stdlib/math.rs`, `math_integer.rs`, `operator/` | `CALLG` |
   | `_struct`, `binascii`, `zlib`, `_codecs`, `_hashlib` on small inputs | `stdlib/struct/`, `binascii.rs`, `zlib.rs`, `codecs.rs`, `hashlib/` | no trace |
   | `_heapq`, `_bisect` (`insort`, `key=`) | `stdlib/heapq.rs`, `bisect.rs` | `CALLG` |
   | `_collections`, `_functools`, `_queue` | `stdlib/collections/`, `functools/`, `queue.rs` | mixed |
   | `_io` writers and readers (P3) | `stdlib/io/` | no trace except `StringIO` |
   | `_sre` (`sub`, `split`, `findall`, `finditer`, `fullmatch`) | `stdlib/sre.rs` | no trace except `match` |
   | `_json`, `_pickle`, `_csv` | `stdlib/json/`, `pickle/`, `csv.rs` | no trace |
   | `_abc`, `_weakref`, `_thread`, `_random` | `stdlib/abc.rs`, `weakref/`, `thread.rs`, `random.rs` | mixed |

   - A native that blocks or releases the GIL (`os.stat`, `socket.send`, `time.sleep`) keeps
     the generic step and says so.
   - Accept: of the 136 kernels, none ends in `mostly fallback` because of a native, and none
     is slower than CPython.
   - JavaScript: the retrofit table of `docs/roadmap/bun-compat.md` ("JIT-visible natives").
3. **Native iterators in traces.**
   - Design: the `__next__` of `itertools` iterators (`chain`, `islice`, `repeat`, `starmap`,
     `accumulate`, `zip_longest`, `product`, `permutations`, `combinations`, `groupby`,
     `pairwise`, `batched`) and of `csv.reader`, `re.finditer`, file objects and
     `dict`/`set` views gets a leaf step; the recorder's `ITER_NEXT_NATIVE` calls it instead of
     refusing the loop (`loop unroll limit`, `mostly fallback`). Iterator objects that do not
     escape are candidates for T3's sinking.
   - Files: `crates/builtins/src/stdlib/itertools/`, `crates/jit/src/record/iter.rs` (T3's).
   - Accept: `product` and `permutations` ≤ 10 ns per item (36–53 ns; CPython 13–16 ns).
   - JavaScript: `Map`/`Set` iterators, `Array.prototype.entries`, `String` iterators.
4. **Bodies slower than CPython's C.** One commit each, with its micro row:
   `posix._path_normpath` (197 → ≤ 50 ns), `binascii.hexlify` (98 → ≤ 20 ns), `zlib.crc32` on
   short input (68 → ≤ 20 ns), `codecs.encode`/`decode` by codec name (189 → ≤ 60 ns),
   `deque.append`/`popleft` (39 → ≤ 8 ns a pair, as IR on the ring buffer), `SimpleQueue`
   (59 → ≤ 20 ns), `math.comb`/`isclose`, `lru_cache` hit (43 → ≤ 15 ns), `weakref.ref()` call,
   `_count_elements`, small `pickle.loads` (596 → ≤ 400 ns), `BytesIO.write` (22 → ≤ 12 ns).

## P3 — Text and binary output and input

Serves fasta (3.7 ms of 37 ms) and every program that prints or reads files.

1. **`print` for every common shape.**
   - Today: the direct path and the trace body take exactly one exact `str` and `end='\n'`
     (`crates/builtins/src/io.rs`); `print(i, s, sep='\t')` is a `CALLG` and four `write` calls.
   - Design: when every argument is an exact `str`, `int`, `float`, `bool` or `None`, and
     `sep`/`end` are exact strings, format straight into the sink's pending bytes; one trace
     body for any argument count. Any other argument (its `__str__` may run Python and must
     interleave with the writes) keeps today's loop.
   - Files: `crates/builtins/src/io.rs`, `crates/builtins/src/stdlib/io/text/wrapper.rs`
     (`exact_write_pair` generalized to a slice of pieces), `memory.rs` for `StringIO` sinks.
   - Visible: output bytes, encoding errors (`UnicodeEncodeError` at the same piece), a
     replaced `sys.stdout`, `flush=True`, sinks with a Python `write`.
   - Tests: `test_print`, `test_builtin`, `crates/cli/tests/jit_text_paths.rs`, corpus cases
     with a custom sink that records each `write` argument.
   - Accept: `print(i, s, sep='\t')` ≤ 60 ns (160 ns), `print(s)` ≤ 45 ns (88 ns); fasta −2 ms.
   - Effort S; risk low.
2. **Write-through sinks make one system call per `print`.**
   - Today: with `-u`, `PYTHONUNBUFFERED`, `line_buffering` or `write_through`, every piece is
     its own `write(2)`: 1.1 µs for `print(s)`, 2.2 µs for two arguments.
   - Design: under item 1's conditions the pieces of one `print` reach the raw file in one
     call. Each `sys.stdout.write()` call keeps its own system call.
   - Visible: the number of `write(2)` calls, and what is on the descriptor if one fails midway.
   - Accept: `print(s)` ≤ 0.6 µs, `print(i, s, sep='\t')` ≤ 0.65 µs under `-u`.
   - Effort S; risk low. Lower priority: PLB does not run this way.
3. **Text and buffered files in traces.**
   - Design: trace bodies for `TextIOWrapper.write`, `readline`, `__next__` and
     `BufferedWriter.write`, `BufferedReader.readline`/`read` on the exact-`FileIO` fast paths
     that `buffered.rs` and `text/wrapper.rs` already have, as `StringIO` has them.
   - Accept: `f.write(short)` ≤ 12 ns (34.8 ns; `StringIO` 17 ns), `for line in f` ≤ 30 ns per
     line (57.8 ns), `bw.write(60 bytes)` ≤ 15 ns (27 ns).
   - Tests: `test_io`, `corpus/t6/io_open`, `corpus/t6/byte_throughput`, the micros of
     `docs/io-perf.md`.
   - Effort M; risk medium (the lock, `closed` and detach states must fail the guard).
4. **`open` to `close`.** 16 µs against CPython's 12 µs for `open`, `read(64)`, `close`.
   - Files: `crates/builtins/src/stdlib/io/open.rs`, `file.rs`.
   - Accept: ≤ 10 µs. Effort S; risk low.
5. **JavaScript.**
   - `console.log` with a format string or several arguments formats natively into one buffer
     (`lib/ts/node/console.ts`, `lib/ts/internal/fd-stream.ts`): ≤ bun's 0.59 µs (1.37 µs).
   - `fs.existsSync`/`statSync`/`writeFileSync`/`readFileSync` (`lib/ts/node/fs.ts`,
     `lib/ts/internal/fs`): ≤ bun on each row.
   - *Needs the user's decision:* writes to a pipe or file made within one turn of the event
     loop are joined into one system call, flushed before the loop blocks, before a child
     starts, on `exit` and on a fatal signal. It would make `console.log` about 10× cheaper;
     the visible change is when bytes reach the reader.

## P4 — HTTP, URLs, e-mail headers, sockets

Serves Python http-server: 20 ms of library Python at 500 requests, after P1's 30 ms of imports.

1. **`_x2_http`, the rest of a request.**
   - Client (`lib/http/client.py`): `status_line(reader)` for `HTTPResponse._read_status`;
     `request_head(method, url, version, headers)` so `putrequest`, the `putheader` calls and
     `endheaders` of `_send_request` produce one buffer; `HTTPResponse.begin`'s header
     interpretation (`Content-Length`, `Transfer-Encoding`, `Connection`) from the parsed
     fields.
   - Server (`lib/http/server.py`): `response_head(version, code, message, headers)` for
     `send_response`/`send_header`/`end_headers`; the `Date` header and `log_date_time_string`
     formatted natively and cached per second; `log_request`'s line.
   - Guards: the class is the exact library class or a subclass that overrides none of the
     bypassed methods (checked once per class and cached on a type-version key); `debuglevel`
     is 0; the audit hooks `http.client.connect` and `http.client.send` fire as before.
   - Files: `crates/builtins/src/stdlib/http.rs`, `lib/http/client.py`, `lib/http/server.py`.
   - Tests: `test_httplib`, `test_httpservers` (times out today in `test_http_client`),
     `test_urllib2_localnet`, corpus cases for subclassed handlers and patched validators.
   - Accept: `http/client.py` ≤ 4 µs of Python per request (11 µs), `http/server.py` ≤ 1.5 µs
     (3 µs).
   - Effort M; risk medium.
2. **`urllib.request.urlopen` for a plain URL.**
   - Today: `Request.__init__` and `OpenerDirector.open` walk `urllib.parse` helpers and the
     handler lists in Python on every call: 12 µs.
   - Design: `_x2_urllib.split(url)` returns scheme, host, port and selector for an ASCII URL
     without credentials or fragments; the owned `urlopen` keeps the installed opener and its
     handler order, and every handler method still runs.
   - Files: new leaf in `crates/builtins/src/stdlib/http.rs`' neighbor `urllib.rs`,
     `lib/urllib/request.py`.
   - Accept: ≤ 4 µs of Python per `urlopen` before the connection.
   - Effort S; risk medium (proxies, redirects and custom openers must take the reference path).
3. **`socket.py`, `socketserver.py`, `selectors.py` per connection.**
   - Design: `socket.makefile` and `SocketIO` construction, `create_connection`'s loop over
     address results, `StreamRequestHandler.setup`/`finish` and `_ServerSelector` registration
     get leaves for the exact classes; the system calls and their order do not change.
   - Files: `crates/builtins/src/stdlib/socket/`, `select/`, new owned `lib/socket.py`
     and `lib/socketserver.py` in the patch-after-upstream style.
   - Accept: ≤ 5 µs of Python per connection, both ends together (about 16 µs).
   - Tests: `test_socket`, `test_socketserver`, `test_selectors`, `corpus/t6/socket_mod`.
   - Effort M; risk medium.
4. **E-mail headers.** `email.parser` already has `_parse_simple_header_lines`; extend the
   same leaf to `email.message.Message.get`/`get_all`/`__getitem__` on the fields list
   (case-insensitive ASCII compare without allocating). Effort S.
5. **JavaScript.** `node:http` is rank ~9; apply items 1–3's split to `lib/ts/node/_http_*.ts`
   only where a profile shows TypeScript above the native parser. `new URL` (6× bun):
   native parse behind `lib/ts/node/url.ts` with lazily materialized components.

**Expected on PLB:** http-server −12 ms. Not reachable from the library: `getaddrinfo` and the
refused `::1` connect (110–150 µs per request here, serialized less by the 20 threads), and the
GIL hand-off (T6). A resolver cache would be visible to programs and is not proposed.

## P5 — Pools, pickle, threads

HANDOFF's T6 edits these files in the current phase; this section is the library-side design
to continue from.

1. **Pool bring-up.** After P1 (imports 19 → 3–8 ms): the worker loop of
   `multiprocessing.pool.worker` and the three handler threads' loops get leaves for
   "read one task, unpickle, …, pickle the result, write it" around the Python call, on exact
   `Connection` objects (`lib/multiprocessing/connection.py`, `reduction.py`,
   `crates/builtins/src/stdlib/multiprocessing.rs`). Accept: `pool16.py` ≤ 30 ms (62.5 ms).
2. **Pickle.** Native and ahead of CPython on dumps; `loads` of small objects is 1.4× behind
   (P2 item 4). `ForkingPickler` with an empty `dispatch_table` overlay uses the native pickler
   directly. Tests: `test_pickle` (4 open: out-of-band buffers), `test_pickletools`.
3. **Thread primitives.** `threading.Condition`, `Event`, `Semaphore` and `Barrier` are
   Python over `_thread.lock`: `Event.set`/`clear` plus a `Condition.notify` cost 845 ns
   (CPython 615 ns), and every wait allocates a lock. A native wait queue in `_thread`
   (`crates/builtins/src/stdlib/thread.rs`) used by the exact classes; `concurrent.futures.Future`
   and `queue.Queue` then wait without Python-level lock traffic. Accept: the micro row ≤ 300 ns;
   `ThreadPoolExecutor.submit` + `result` ≤ CPython's. Tests: `test_threading` (times out
   today), `test_concurrent_futures`, `test_queue`, `corpus/t6/threading_mod`.
4. **JavaScript.** Worker start and `postMessage` (T6's `wk.js`: 34.6 ms against bun's 29.5 ms).

## P6 — Module families, by use in ordinary programs

1. **`datetime` as native types.** The largest gap in the library.
   - Today: `_datetime` is `_pydatetime` compiled with renamed slots: arithmetic 23–77× CPython,
     `now()` 9×, import 2.5–2.7 ms. Native already: `fromisoformat`, `fromtimestamp`,
     `timetuple`, `timezone.fromutc` (`crates/builtins/src/stdlib/datetime.rs`).
   - Design: `date`, `time`, `datetime`, `timedelta`, `timezone` and `tzinfo` as native types
     with CPython's packed layouts; `tzinfo` subclasses and `strftime` hooks call Python as
     CPython's C does. `_pydatetime` stays importable and separate. `NativeSig`s for
     constructors of immediates, arithmetic and comparisons.
   - Visible: subclasses (`__new__` signatures, `__reduce_ex__` bytes for protocols 0–5,
     `fold`), `repr`/`str`/`isoformat`/`__format__`, `hash`, mixed-type comparison results,
     overflow messages, the C API capsule and `capi::datetime_fields` (pandas reads `_year`).
   - Tests: `test_datetime` (1,160 run, 1 open), `test_zoneinfo` (279), `test_strptime`,
     `test_email`, `capi/tests/t_tzinfo.c`, `corpus/t6/py315_datetime`.
   - Accept: `dt + td` ≤ 30 ns (1,858 ns), `now()` ≤ 250 ns (3.1 µs), `import _datetime`
     ≤ 0.1 ms; http-server import −2.7 ms.
   - Effort XL (several commits: `timedelta`, `date`, `time`, `datetime`, C API); risk high.
2. **`collections`.** `deque` and `_count_elements` in P2. `namedtuple._make`/`_replace` and
   `Counter.most_common` as leaves (1.16–1.3×). `OrderedDict` belongs to T5.
3. **`functools`.** `lru_cache` hit with one hashable positional argument probes the cache
   dict in IR; `partial` calls inline the target with the bound arguments;
   `cached_property.__get__` as a leaf on the instance dict. Files:
   `crates/builtins/src/stdlib/functools/`. Tests: `test_functools` (5 open: `partial`
   reentrancy). Accept: each ≤ CPython's time.
4. **`bisect`, `heapq`.** `bisect_left`/`bisect_right` on exact lists of floats or ints as an
   IR loop instead of the `bisect_float` helper and trace body; `insort` and `key=` as leaves;
   `heappush`/`heappop`/`heapreplace` as trace bodies. Accept: `bisect` on 15 floats ≤ 3 ns
   (6.2 ns); fasta −1.5 ms; `heapq` pair ≤ 60 ns (140 ns).
5. **`struct`, `binascii`, `base64`, `zlib`, `hashlib`, `codecs`.** A `Struct` with a
   fixed-size format packs and unpacks as IR stores and loads; `base64`'s Python wrappers get
   leaves over `binascii`; small-input `hashlib` constructors skip the name lookup. Accept:
   pack + unpack ≤ 30 ns (100 ns), `b64encode` + `b64decode` of 1 KiB ≤ CPython's 2.3 µs
   (3.1 µs). JavaScript: `Buffer.toString('base64'|'hex')`, `TextEncoder`/`TextDecoder`,
   `crypto.createHash` on short input (3.7–5.5× bun).
6. **String formatting.** Float and int format specs in f-strings and `str.format` without a
   helper call per field; `str.format` with a constant format string compiled to the plan
   f-strings use. Accept: `f'{i} {x:>8.3f} {s!r}'` ≤ 200 ns (386 ns, CPython 288 ns).
   JavaScript: template literals with `toFixed`/`padStart`, `util.format`, `util.inspect`.
7. **`os`, `posixpath`, `os.environ`.** No rewrite: warm `join`/`basename`/`splitext` are 2×
   ahead of CPython as compiled Python. `_Environ.__getitem__`/`get` as a leaf on the
   exact class with the standard encoders (254 → ≤ 60 ns); `normpath` in P2; cold cost in P1.
   JavaScript: `path.join`/`basename` (1.7× bun) as natives on one-byte strings.
8. **`abc`, `typing`, `operator`.** `isinstance(x, ABC)` in a trace: a guard on `_abc`'s
   invalidation counter and the object's type, then the constant; `typing` subscription
   through its `lru_cache` (item 3); `attrgetter`/`itemgetter`/`methodcaller` objects called
   in a trace lower to the attribute load, subscript or method call they stand for. Accept:
   `isinstance(i, numbers.Number)` ≤ 5 ns (132 ns), an `attrgetter` and a `methodcaller` call
   together ≤ 10 ns (68 ns), `typing.List[int]` ≤ CPython's time.
9. **`json`.** Native and 2× ahead of CPython; `dumps` with `indent`, `sort_keys` or
   `separators` goes through several Python frames before `_json`. One leaf from `json.dumps`
   for default `cls` and hooks. JavaScript: parity with bun; no work.
10. **`re`, warm.** `re.sub`/`split`/`findall` module functions resolve the cached pattern in
    one leaf (`_sre.cached`) instead of `_compile`'s Python; pattern methods in P2.
11. **`logging`.** A record that reaches a `StreamHandler` costs 2.8 µs, CPython's 2.9 µs.
    `LogRecord.__init__` (time, path split, thread and process names), `%`-formatting and
    `Formatter.format` for the default style as one leaf each on exact classes. Accept:
    ≤ 1.0 µs. Tests: `test_logging`. Effort M; risk medium (every attribute of a record is
    public).
12. **`asyncio`.** `_asyncio` is native; the event loop (`base_events._run_once`,
    `selectors`, `Handle._run`) is Python: `sleep(0)` 1.17×, `gather` 1.35× CPython. A native
    ready-queue and timer-heap step for the exact default loop. After P1, where
    coro-prime-sieve's 25 ms are.
13. **`decimal`.** C through `capi`, 5.2× CPython; the cost is binding C objects
    (`docs/accelerators-status.md`). Fix in `crates/capi` first; a Rust `_decimal` only if that
    fails.
14. **No work planned:** `enum`, `dataclasses`, `argparse`, `textwrap`, `shlex`, `fractions`,
    `statistics`, `copy`, `pprint`, `urllib.parse`, `ipaddress`, `random`, `pathlib`: ahead of
    or level with CPython warm; P1 covers their cold cost.

## Module summary

| Module | Today | Measured | Target | Phase | Effort | Risk |
|---|---|---|---|---|---|---|
| `print`, `io` text and buffered writers | native; one-`str` fast path | 88 ns a line (0.5× CPython); 160 ns for two arguments; `write` not in traces | every common shape direct; in traces | P3 | S–M | low–medium |
| `site`, `os`, `_collections_abc` | Python, run at every start | 2.0–2.8 ms | start-up snapshot (T1), images | P1 | XL | high |
| `posixpath`, `os.environ` | Python; `_path_normpath` native | `join` 0.5×, `normpath` 3.2×, `environ.get` 1.9× | fix body, one leaf | P2, P6 | S | low |
| `http`, `urllib`, `email`, `socket`, `socketserver` | Python with `_x2_http` leaves for headers | 40 µs a request; 30 ms import | leaves for the whole request | P1, P4 | M | medium |
| `json` | native `_json`, owned package | 0.5× CPython | one leaf for `dumps` options | P6 | S | low |
| `pickle` | native | dumps 0.56×, loads 1.4× | body | P2 | S | low |
| `multiprocessing`, `concurrent.futures` | Python over natives | `Pool()` 12–27 ms, 19 ms of it imports | imports, loop leaves | P1, P5 | M | medium |
| `threading`, `queue` | Python over `_thread` | `Event`/`Condition` 1.4×, `SimpleQueue` 2.9× | native wait queue | P5 | M | medium |
| `re` | Python compiler, native engine | cold compile 5.6×, first match up to 8 ms, warm 1.0–1.3× | native compiler, tier policy | P1, P6 | L | medium |
| `bisect`, `heapq` | native | 0.17–0.5×; helper calls | IR and trace bodies | P6 | S | low |
| `collections`, `functools`, `itertools` | native cores | `deque` 2.3×, `lru_cache` 1.6×, combinatorics 3× | bodies, trace steps | P2, P6 | M | medium |
| `struct`, `binascii`, `zlib`, `codecs`, `base64`, `hashlib` | native | 1.4–4.3× | bodies, leaf declarations | P2, P6 | S each | low |
| string formatting | native helpers | f-string 1.3× | no helper per field | P6 | M | low |
| `logging` | Python | 1.0×; import 12 ms | leaves, imports | P1, P6 | M | medium |
| `datetime` | Python compiled as builtin | 9–77× | native types | P6 | XL | high |
| `asyncio` | native futures and tasks, Python loop | 1.2–1.35×; import 25 ms | imports, loop step | P1, P6 | L | medium |
| `abc`, `typing`, `operator` | native cores, Python on top | 1.8–2.3× | trace lowerings | P6 | S each | low |
| `decimal` | C through `capi` | 5.2× | cheaper C objects | P6 | M | medium |

## Order

| Milestone | Units | Done when |
|---|---|---|
| M1 | P0; P1 items 1–3; P3 items 1 and 3; P6 item 4 | library rows in the micro table; fasta ≤ 33 ms; http-server set imports ≤ 27 ms |
| M2 | P1 item 4 (if approved); P4 | http-server ≤ 120 ms, coro-prime-sieve ≤ 33 ms |
| M2b | P1 item 5 (after T1's snapshot) | http-server ≤ 110 ms, coro-prime-sieve ≤ 18 ms, knucleotide and spectral-norm −16 ms each |
| M3 | P2; P5 | no library kernel slower than CPython; `pool16.py` ≤ 30 ms |
| M4 | P6 | `datetime` at CPython's speed; every row of the "× CPython" table ≤ 1.0 |

Units within a phase are independent, one commit each. P2 item 1 precedes the rest of P2 and
the trace-body parts of P3 and P6. P1 item 5 follows T1's snapshot.
