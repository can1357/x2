# Python standard library in Rust: roadmap

Goal: no Python program spends measurable time in standard-library plumbing, cold or warm. The
direction is to port most of the library to Rust: a ported module is built from compiled-in
Rust when it is imported, so nothing is read, compiled or executed for it, and its functions
run as native code from the first call. The yardstick is
[Programming Language Benchmarks](https://programming-language-benchmarks.vercel.app) (PLB, run as
`cargo x plb-place`) first, then how much ordinary Python code uses a module. The JavaScript
library (`lib/ts/node`, `lib/ts/internal` over `crates/vm/src/js_runtime`) has the same layering,
already took this route for `node:events`, streams, `net` and `http` (ADR 0200), and is listed
phase by phase.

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
`_pydatetime`'s source compiled as a builtin. What is left is the Python half of the library.

**Imports are the largest library cost on PLB.** Import self time (`-X importtime`, best of 7):

| Program's imports | Total | Modules | Python modules | Their lines | Their time |
|---|---|---|---|---|---|
| http-server (153.5 ms) | 32.9 ms | 153 | 111 | 64,482 | 27.9 ms |
| coro-prime-sieve (39.8 ms): `asyncio` | 25.8 ms | 143 | 105 | 64,908 | 24.3 ms |
| knucleotide, spectral-norm: `multiprocessing`, then `Pool(1)` | 18.1 ms | 138 | 93 | 53,945 | 16.4 ms |
| regex-redux: `re` | 5.2 ms | 36 | 24 | 14,413 | 4.8 ms |
| json-serde: `codecs, json, hashlib` | 3.3 ms | 27 | 17 | 8,173 | 2.9 ms |
| lru: `collections` | 3.3 ms | 25 | 15 | 7,811 | 2.9 ms |
| every start: `site` | 2.2 ms | 17 | 11 | 5,374 | 2.0 ms |

The union is 166 Python modules, 100,118 lines, 40.6 ms. By package, self time in µs (lines):

| | | | |
|---|---|---|---|
| `_ssl` (C, loads OpenSSL) 3,677 | `asyncio` 3,558 (12,651) | `html` 3,539 (2,645) | `_datetime` 3,333 |
| `email` 1,897 (5,341) | `multiprocessing` 1,610 (5,808) | `compression.zstd` 1,462 (753) | `textwrap` 1,332 (475) |
| `urllib` 1,136 (3,742) | `http` 1,130 (3,061) | `ssl` 1,074 (1,600) | `logging` 1,033 (2,369) |
| `re` 1,011 (2,619) | `enum` 974 (2,198) | `inspect` 815 (3,511) | `selectors` 804 (603) |
| `socket` 706 (1,003) | `json` 684 (1,377) | `site` 579 (1,159) | `codecs` 563 (1,125) |
| `ipaddress` 495 (2,431) | `operator` 493 (475) | `signal` 482 (94) | `tokenize` 479 (644) |
| `_collections_abc` 442 (1,183) | `importlib` 420 (487) | `traceback` 409 (2,090) | `pathlib` 409 (1,811) |
| `encodings` 388 (897) | `concurrent` 378 (759) | `shutil` 330 (1,663) | `collections` 322 (1,667) |
| `functools` 322 (1,208) | `os` 309 (1,217) | `locale` 304 (2,007) | `subprocess` 296 (2,509) |
| `threading` 278 (1,780) | `pickle` 259 (1,955) | `random` 249 (1,087) | `tempfile` 190 (1,057) |

What a module body spends its time on:

- **Class factories written in Python.** A four-member `IntEnum` takes 59 µs to create, a
  four-member `IntFlag` 114 µs, a 60-member enum 1,034 µs (17 µs a member); `http` (`HTTPStatus`)
  alone is 0.5–0.8 ms, and `socket`, `signal`, `ssl`, `re`, `inspect` and `compression.zstd` pay
  the same way. `namedtuple()` takes 21 µs.
- **Regular expressions compiled at import**: 151 µs per pattern cold (CPython 27 µs); the 32
  of the http-server set take 2.0 ms; `textwrap`, `tokenize` and `email.header` are mostly this.
- **First execution of big constant tables**: `html/entities.py` 3.3 ms, then 0.11 ms.
- **Loading code from the cache**: 43 µs a module.
- **Dependencies imported for paths the program never takes.** `-X lazy_imports=all` shows
  the size: the http-server program then loads 106 modules instead of 167, coro-prime-sieve 109
  instead of 144, a `Pool` program 77 instead of 144. (The switch itself is not the plan: the
  user declined lazy imports. A ported module simply has no implementation imports.)

**What a native module costs to import**, the target for every port: `_heapq` 15 µs, `_json`
25 µs, `_struct` 30 µs, `select` 17 µs (4 types, 54 names), `_socket` 40 µs (7 types, 233
names). Roughly 5 µs per type and 0.1 µs per name. The JavaScript side confirms it: the Rust
`node:events`, `stream`, `net` and `http` load in 0.003–0.63 ms in x2, against 0.84–2.5 ms in
bun and up to 2.2 ms in node.

**First calls cost two to six times CPython's**, and some far more:

| First call (µs) | x2 first | x2 warm | CPython first | CPython warm |
|---|---|---|---|---|
| `urllib.parse.urlsplit` | 31.7 | 0.10 | 11.3 | 0.07 |
| `json.dumps` of a small dict | 24.9 | 0.53 | 8.9 | 1.05 |
| `email.parser.Parser().parsestr` (4 headers) | 262 | 9.5 | 67.7 | 7.8 |
| `http.client.parse_headers` | 67.9 | 2.2 | 35.0 | 9.7 |
| `re.compile`, 23 distinct patterns, each | 151 | 26 | 27 | 22 |
| `textwrap.wrap` | 9,799 | 12.7 | 38.6 | 18.3 |
| `datetime.now().isoformat()` | 115 | 6.0 | 10.5 | 0.72 |

`textwrap.wrap`'s first call is the first match of `wordsep_re`: 8.3 ms, then 13 µs. A simple
pattern's second match costs 20.6 µs after a 3.9 µs first one. Both are the regex engine
(`crates/regex`) preparing a faster tier. PLB programs live here: library code that runs 500
times never reaches a trace (http-server has 0% of its samples in compiled code).

**Natives from compiled code.** One loop iteration making one call; the empty loop is 0.2 ns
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
them), 35 ended with no trace for that reason and 31 have `CALLG` in a trace. Across the 136, x2
is slower than CPython in 74, by more than 1.5× in 26. Every port adds natives, so this matters
more as the plan proceeds (P4).

**Warm operations slower than CPython.** x2 time ÷ CPython 3.13 time:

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
| `threading.Event` and `Condition` round | 1.4 | Python over `_thread.lock` |
| `open`, `read(64)`, `close` | 1.3 | native path |
| f-string with a float format spec | 1.3 | helper per field |
| `TextIOWrapper.write`, line iteration, `re.split`, `re.findall`, `re.sub` | 1.2–1.3 | no trace |

Ahead of CPython warm as compiled Python (their cost is the cold start): `os.path.join` (0.51),
`json.dumps`/`loads` (0.47–0.49), `pickle.dumps` (0.56), `heapq` (0.49), `bisect` (0.17–0.19),
`threading.Lock` (0.36), `logging` below its level (0.20), `http.client.parse_headers` (0.19),
`dataclasses`, `enum` lookups, `urlsplit`, `argparse`, `textwrap`, `fractions`, `random`. A port
must not make these slower: a Rust body reached through a generic step can lose to inlined
Python, which is why P4 item 1 precedes the warm acceptance figures of the ports.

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

**Pools** (PoolsPickleGil's measurements): `from multiprocessing import Pool` and what `Pool()`
needs import 111 modules in about 13 ms; without `traceback`, `subprocess`, `runpy` and
`tempfile` (which brings `shutil` and the compression modules) it is 56 modules in 6.5 ms. A
spawned worker spends about 16 ms on imports. Under `fork`, `Pool(16)` spends about 19 ms in
`Pool()`, mostly 16 `fork()` calls at 0.65 ms each, as CPython does. 1,000 single-task round
trips through `Pool(1)` take 195–270 ms against CPython's 61–71 ms (GIL hand-off between the
handler threads). Unpickling a dict with 1,000 string keys takes 216 µs against 166 µs.

**JavaScript.** `console.log` and `process.stdout.write` make one `write(2)` per call into a pipe or
file in x2, bun and node alike (0.5–0.9 µs per line). Module loads: `node:fs` 5.1 ms (bun 0.56),
`path` 0.89 ms (0.07), `crypto` 0.82 ms (0.30), `util` 0.74 ms, `child_process` 0.70 ms,
`zlib` 0.59 ms, `assert` 0.45 ms; these are the TypeScript modules. x2 against bun, per operation:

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

## What a port is

A port replaces one library module's Python source with Rust that builds the same module: the
same names, the same classes with the same attributes and methods, the same exceptions. It is
ADR 0200 (Node's classes in Rust) applied to Python. The port kit (P1) provides the pieces:

- **Native library module.** A Rust `init(vm)` under `crates/builtins/src/stdlib/`, registered
  under the module's public name. The module object keeps the upstream file's `__file__`,
  `__spec__` (origin, `cached`, the loader class source modules have today), `__path__` for a
  package and `__doc__`. So `os.path.dirname(os.__file__)`, `inspect.getsource(module)`,
  `inspect.getsource(Class)`, `pkgutil`, `python -m http.server` (which runs the source as
  `__main__`) and submodules that stay Python keep working. It is not added to
  `sys.builtin_module_names`.
- **Rust classes** (`#[native(py, open)]`). A heap class built as a class statement builds
  one, `type(name, bases, namespace)` with the upstream metaclass, so it can be subclassed,
  mixed into multiple inheritance, and have its attributes assigned
  (`TCPServer.allow_reuse_address = True`). Methods are natives that accept any receiver.
  Instances are ordinary objects: state lives in instance attributes under the upstream
  names, private ones included (`handler.rfile`, `conn._HTTPConnection__response`), so
  `vars()`, `copy` and default pickling are unchanged.
- **Protocol calls.** Wherever the source writes `self.method(...)` or reads `self.attr`, the
  Rust goes through attribute lookup, with a per-interpreter cache keyed by the type's
  version; when the lookup finds the port's own native it calls the Rust body directly. So
  `do_GET`, `log_message`, `Handler.emit`, `Thread.run`, `Queue._put` and every other override
  runs, and so does a method replaced on the class or the instance.
- **Module globals stay patchable.** Wherever the source reads a global of its own or of
  another module at call time (`socket.create_connection`, `time.time`, `_MAXLINE`,
  `logging.raiseExceptions`), the Rust reads the module dict through a cell cached on the
  dict's keys version. `mock.patch('socket.socket')` and `http.client._MAXLINE = 100` work.
- **Precompiled Python members.** Generator functions, coroutine functions and functions
  whose identity as Python functions is API (decorator results such as `singledispatch`'s
  wrapper) stay Python: x2-owned source next to the Rust (`stdlib/<module>/members.py`,
  derived from upstream), compiled at build time and embedded, as
  `crates/builtins/build.rs` does for `stdlib/interp_glue`. A unit may also leave rarely used
  members there (it lists them); they are real functions with `__code__`.
- **Fallback.** `-X native_stdlib=off` (or a comma list of module names) loads the upstream
  source instead. A start with `X2_STDLIB`, or with a library directory that is not the pinned
  3.15.2 one, does the same for every module.

A port removes what it replaces: the owned copy in `lib/` (`lib/http/client.py`,
`lib/http/server.py`, `lib/email/parser.py`, `lib/urllib/request.py`, `lib/json/`,
`lib/multiprocessing/`), its entry in `crates/vm/src/import/owned.rs`, and private accelerators
that existed only for it (`_x2_http`).

## Rules

- **Same surface.** For every public and private name of the module and its classes:
  `__module__`, `__qualname__`, `__name__`, `__doc__`, the signature (`__text_signature__`,
  so `inspect.signature` and `help()` agree with upstream), default values, `__all__`, `dir()`,
  the MRO and metaclass, class-attribute values, `__slots__`, `property`/`classmethod`/
  `staticmethod` objects, `__init_subclass__` and `__class_getitem__` behavior. `cargo x
  stdlib-surface` (P0) compares each port with its source loaded by x2 itself.
- **Same behavior on every input.** Results, mutation of arguments, the order of calls into
  user code (`__str__`, `__eq__`, `__hash__`, `__fspath__`, callbacks, overridden methods),
  audit events and their arguments, warnings (category, text and the file and line
  `stacklevel` selects), exception types, messages, `args`, attributes, `__cause__`,
  `__context__` and `__notes__`. Ports follow the 3.15.2 source function by function.
- **Same pickles.** Module-level functions and classes pickle by reference under the same
  qualified names; instances reduce to the same tuples; exceptions round-trip.
- **Same extension points.** Everything a subclass or a caller can replace in CPython can be
  replaced: handler methods, `logging` factories and classes (`setLoggerClass`,
  `setLogRecordFactory`, `Filter`, `Formatter`, `Handler` hooks), `Thread.run`, executor and
  queue hooks, opener handlers found by method name, policy objects.
- **Threads, signals, forks.** Blocking system calls release the GIL and retry on `EINTR`
  (`docs/contracts/builtins.md`, "GIL releases in native modules"); long loops poll for signals;
  `os.register_at_fork` handlers and `atexit` callbacks are registered when upstream registers
  them, at import if upstream does; per-interpreter state lives in `StateKey` slots.
- **Every native is JIT-visible.** A native ships with an intrinsic, a `NativeSig`, a trace
  body or a leaf declaration (P4), or with a one-line reason it cannot have one (it runs
  Python, inspects frames, or blocks).
- **Generalize.** A port covers its whole module; a family (the `email` leaf modules, the
  selector classes) is ported together; the JavaScript counterpart is listed with it.

**What changes, by the user's direction** (identical to what CPython's own C modules show):

- A ported function is a `builtin_function_or_method`: no `__code__`, `__globals__` or
  `__defaults__`; `inspect.isfunction` is false and `inspect.getsource(function)` raises, while
  `inspect.signature` works. Members kept as precompiled Python are unaffected.
- Library frames no longer appear in tracebacks, `sys.settrace`, `sys.monitoring`, profilers
  or `pdb` steps. A traceback goes from the user's call to the user's callback.
- A ported module does not import the modules its source imported only for its
  implementation. An attribute that was such a module (`multiprocessing.pool.traceback`,
  `http.client.ssl`) is answered by the module's `__getattr__`, which imports it then; `dir()`
  lists it. Until then it is absent from `sys.modules`. Names upstream re-exports from another
  module are real attributes.

## How the JIT sees native code

- **Intrinsic** (`MethodDef::as_intrinsic`, `objects::typeobj::Intrinsic`): the recorder lowers
  the call to IR. For operations that are a few machine instructions on exact types.
- **Typed call** (`MethodDef::with_sig`, `objects::NativeSig`, ADR 0184; `#[native]` functions
  declared `pure` get one, ADR 0201): unboxed arguments, declared effects (`PURE`, `READS`,
  `WRITES`, `ALLOCATES`, `THROWS`, `CALLBACKS`). Pure and read-only calls take part in CSE and
  hoisting. A wrong effect set is a miscompile.
- **Trace body** (`MethodDef::with_trace`, optionally `with_probe`): a non-reentrant boxed
  body called without the write-back. `None` means "declined, nothing happened" and the trace
  leaves through its snapshot. `print`, `StringIO.write`, `deque.append` and `re.Pattern.match`
  use it.
- **Generic step** (`CALLG`): everything else.

What makes a call cheap in a trace: no snapshot write-back, no `pc` publication unless it
allocates or raises, no reload of values the call cannot have changed, and effects precise
enough that guards and loads move across it. A ported method that calls back into Python (a
protocol call that finds an override) is a generic step; the same method on an exact library
class, where the cache proves no override, can be a leaf.

## Testing

- **CPython's own tests.** `Lib/test` of the 3.15.2 source tarball, each module in both modes
  (defaults and `--jit=off --baseline=off`) against the oracle, compared by normalized test ID.
  `docs/cpython-tests-status.md` has the Nov 18 result for 439 invocations. Modules of this plan
  with open differences there: `test_io` 28 (and a timeout in
  `CMiscIOTest.test_daemon_threads_shutdown_stderr_deadlock`), `test_asyncio` 26,
  `test_ordered_dict` 9, `test_strptime` 7, `test_functools` 5, `test_pickle` 4, `test_os` 3,
  `test_format` 2, `test_decimal` 2, `test_tempfile` 2, `test_collections` 1, `test_struct` 1,
  `test_email` 1, `test_datetime` 1; timeouts in `test_httpservers`, `test_threading`,
  `test_logging` (defaults only) and `test_multiprocessing_*`. Clean there: `test_print`,
  `test_posixpath`,
  `test_genericpath`, `test_site`, `test_json`, `test_re`, `test_enum`, `test_abc`,
  `test_bisect`, `test_heapq`, `test_itertools`, `test_operator`, `test_deque`,
  `test_defaultdict`, `test_httplib`, `test_urllib`, `test_urllib2`, `test_urlparse`,
  `test_socket`, `test_socketserver`, `test_selectors`, `test_concurrent_futures`, `test_queue`,
  `test_binascii`, `test_zlib`, `test_codecs`, `test_base64`, `test_textwrap`, `test_string`,
  `test_time`. A port may not add a difference to its gate modules. Tests that
  inspect the Python implementation itself (`__code__`, source lines of library functions,
  library frames in a traceback) go to the module's remainder file with the reason
  `native-port`, each one reviewed.
- **Surface.** `cargo x stdlib-surface <module>` (P0) must report no difference beyond
  "function became builtin".
- **Port against source.** Every corpus case and fixture of a ported module also runs with
  `-X native_stdlib=off`; the outputs must match byte for byte.
- **Corpus.** `cargo x corpus t6`: oracle-blessed programs per module (`corpus/t6/enum`,
  `py315_enum`, `py315_re`, `collections`, `functools`, `io_open`, `socket_mod`, `select_mod`,
  `threading_mod`, `multiprocessing_mod`, `json_mod`, `py315_datetime`, …). Each port adds
  cases for what the rules protect: a subclass overriding each documented hook, a patched
  module global, a patched class attribute, invalid arguments, pickling, a mixin.
- **Tiers.** `crates/cli/tests/jit_*.rs`: results agree under `--jit=off --baseline=off`,
  `--baseline=always`, the defaults with `--jit-hotloop=50`, `--jit-stress` and
  `--deopt-stress`; declared natives appear in traces as declared (`jit_trace_shapes.rs`).
- **Speed.** A `bench/micro` row per unit: `import_<module>` cold and the per-call rows named
  in the unit.

## P0 — Gates

1. **Timed programs get a clean environment.** Done with `cb548372df`: `bench.timing_env()`
   drops `PYTHONUNBUFFERED` and the other variables that change what is timed.
2. **Library rows in the micro table.**
   - Files: `bench/micro/stdlib_<family>.py` (the 136 kernels grouped by family, one printed
     checksum each), `bench/micro/import_<set>.py` and `import_<module>.py` (timed cold with
     `cargo x micro --fast --metric=cpu`), the `.js` counterparts for the JavaScript tables,
     `corpus/tools/micro.py` if a row needs a fresh process per run.
   - Accept: the rows reproduce the tables above within 15%.
3. **A versioned runner for CPython's suite.** The sweep's harness lived in `target/scratch/`
   and was lost with `target/`.
   - Files: `corpus/tools/cpython_suite.py`, `xtask/src/main.rs` (`cargo x cpython-suite
     test_re test_io …`), `corpus/cpython_suite/<module>.remainder`.
   - Design: fetch `Lib/test` at the pin through `corpus_cache`; run each module under the
     oracle and x2 in both modes; compare normalized IDs; fail on a difference that is not in
     the module's remainder file.
   - Accept: reproduces the counts listed under "Testing".
4. **`cargo x stdlib-surface`.**
   - Files: `corpus/tools/stdlib_surface.py`, `xtask/src/main.rs`.
   - Design: run x2 twice on a probe that imports the module, once with
     `-X native_stdlib=off`, and diff: module `dir()` and `__all__`; for each class its
     metaclass, MRO, `__dict__` keys in order, `__slots__`, `__doc__`; for each callable its
     kind, qualified name, signature and `__doc__`; `repr` of data attributes. Depends on P1
     item 1 for the switch.
   - Accept: reports no difference for a module that is not ported, and the planted
     differences of its own test module.

## P1 — Port kit

Prerequisite of every port. None of it touches `crates/jit`.

1. **First execution of constant-heavy code.**
   - Today: `html/entities.py` takes 3.29 ms on its first execution and 0.11 ms on the second;
     CPython 0.19 ms. A 2,231-entry dict display compiled from a string runs in 0.09 ms, so the
     display itself is not the cost; the cause is not established.
   - Files: wherever a profile of the first execution points; expected in the code loader
     (`crates/vm/src/import.rs`, the code cache of ADR 0033/0195) or constant materialization.
   - Accept: first execution ≤ 0.4 ms; importing the http-server set drops by 3 ms.
   - JavaScript: the same check for a module with thousands of string literals.
   - Effort S–M; risk low.
1. **Native library modules.**
   - Files: new `crates/builtins/src/stdlib/port.rs` (registration and the module
     constructor), `crates/builtins/src/stdlib.rs` (the table), `crates/vm/src/import.rs` (the
     source loader's `exec_module` runs a registered port; `importlib.reload` runs it again
     on the same module object), `crates/vm/src/program.rs` (`-X native_stdlib`,
     `X2_NATIVE_STDLIB`), `docs/contracts/builtins.md`, an ADR.
   - Design: "What a port is", first and last bullets, and module `__getattr__`/`__dir__` for
     implementation imports. The decision "is this the pinned library" is made once per
     process.
   - Tests: a test port of a small module in `crates/builtins/tests/`: metadata equal to the
     source module's, `reload`, `runpy`, the switch, `X2_STDLIB`.
   - Accept: an empty port imports in ≤ 10 µs.
   - Status (awaiting build; ADR 0217): `vm::import::{LibraryPort, register_port,
     PortModule, NativeStdlib, set_native_stdlib}` in `crates/vm/src/import/port.rs` (the
     loader hook, the once-per-process pin decision, the switch, the implementation-import
     `__getattr__`/`__dir__`), `-X native_stdlib`/`X2_NATIVE_STDLIB` in `program.rs`,
     `crates/builtins/src/stdlib/port.rs`; tests `crates/builtins/tests/port_kit.rs` (a
     `colorsys` port against its source) and `native_stdlib_chooses_the_ports_that_run`. An
     empty port costs the import's find and module creation: 8–9 µs warm on HEAD for a
     library module (`colorsys` import 25.4 µs less its `exec_module` 16.5 µs), plus one
     dict store.
2. **Rust classes for Python, protocol calls, module cells.**
   - Files: `crates/pybi` (the `open` form for `py`), `crates/vm/src/binding.rs`,
     `crates/vm/src/binding/open.rs`, `class.rs`, a Python property cache next to
     `crates/vm/src/js_runtime/node/ic.rs` sharing its design, `crates/builtins/tests/native_class.rs`,
     `docs/contracts/builtins.md`.
   - Design: "What a port is", bullets two to four. Python specifics: keyword and default
     binding through the Clinic binder (`crates/builtins/src/stdlib/clinic.rs`) with the
     upstream signature text; real `property`, `classmethod` and `staticmethod` objects over
     natives; `bases` may be Python classes, other ports, or native types (`dict`,
     `io.BufferedIOBase`, `_socket.socket`, `Exception`); the metaclass is honored;
     `__init_subclass__` and `__set_name__` run. Exceptions are built the same way. A class
     may carry a hidden payload (ADR 0201's subclass layout) only at the root of a hierarchy
     that upstream never mixes with another payload-carrying base; mixins never do.
   - Tests: subclass and override, replace a method on the class and on an instance, multiple
     inheritance with a Python class, `super()` into and out of Rust, `copy`, pickle,
     keywords and defaults errors worded as Python's, a patched module global.
   - Accept: a 30-method class is created in ≤ 15 µs; a protocol call that finds the native
     costs ≤ 5 ns over a direct call.
   - Status (awaiting build; ADR 0218): `#[native(py, open)]` (`crates/pybi/src/open_py.rs`)
     makes a `vm::binding::PyOpenClass`, built by `vm::class::build_open`; methods are
     `MethodDef::any_receiver` method descriptors; arguments bind through
     `vm::binding::bind` (Python's rules and messages, shared with `vm::call`; the Clinic
     binder words errors as C functions do, so it is not used); `vm::binding::protocol`
     (`getattr`, `setattr`, `method`/`Found::is`, `super_method`, `Global`). Tests in
     `crates/builtins/tests/native_class.rs` (`python_open_classes_behave_as_their_class_statements`,
     `creating_an_open_class_again_replaces_the_installed_one`). Estimates: `type()` with 30
     functions takes 1.5–3.4 µs on HEAD; `build_open` adds per member one native allocation,
     one interned key and one namespace store (about 0.1 µs), so 5–7 µs for 30 methods. A
     protocol call that finds the native adds two state-table loads, one hashed two-way probe,
     a type-version compare, a shadow check and a definition compare: 3–5 ns.
3. **Precompiled Python members.**
   - Files: `crates/builtins/build.rs` (generalize `build_interp_glue` to every
     `stdlib/<module>/members.py`), new `crates/builtins/src/stdlib/port/members.rs`.
   - Design: the unit is compiled and verified at build; at module init each named function
     or class body is instantiated with the port's module dict as globals. Code objects are
     named like the upstream file, so tracebacks and `inspect.getsource` show its lines
     where the text is unchanged.
   - Accept: 50 functions are instantiated in ≤ 20 µs.
   - Status (awaiting build; ADR 0217): `build_port_members` in `build.rs` and
     `src/stdlib/port/prepare.rs` (shared with the build; `build_interp_glue` compiles through
     its `embed`), `port::members::{Members, instantiate, compile}` with one generated static
     per `members.py`; `# port:` header and forward `# line N` directives keep upstream line
     numbers. Estimate for 50 functions: 11–13 µs on HEAD for loading a 50-function blob and
     creating the functions (`exec_module` of a cached 50-`def` module less an empty one; the
     embedded image skips the file read and checksum included there).
4. **Class factories in Rust: `enum`.** The first port, because other ports build enums.
   - Today: 974 µs to import; class creation 59–1,034 µs (above).
   - Files: new `crates/builtins/src/stdlib/enum_.rs` (+ `enum_/`).
   - Rust classes: `EnumType` (metaclass: `__prepare__`, `__new__`, `__call__`, `__getitem__`,
     `__iter__`, `__len__`, `__contains__`, `__members__`, `__dir__`, `__setattr__`,
     `__delattr__`, `_create_`, `_convert_`), `_EnumDict`, `Enum`, `IntEnum`, `StrEnum`,
     `ReprEnum`, `Flag`, `IntFlag`, `auto`, `property`, `member`, `nonmember`, `FlagBoundary`,
     `EnumCheck`; functions `unique`, `verify`, `global_enum`, `_simple_enum`,
     `_test_simple_enum`, `pickle_by_global_name`, `pickle_by_enum_name`, `show_flag_values`.
   - Visible: user enums with their own `__new__`, `__init__`, `_missing_`,
     `_generate_next_value_`, `_ignore_`, `_order_`, mixin types and descriptors (each called
     in upstream's order); `_member_map_`, `_member_names_`, `_value2member_map_`,
     `_unhashable_values_` (libraries read them); aliases, pseudo-members of flags, boundary
     errors, `repr`/`str`/`format`, hashing, pickling by value and by name.
   - Tests: `test_enum` (clean), `corpus/t6/enum`, `py315_enum`, `test_signal`, `test_socket`,
     `test_http` enum cases, `test_re` flag cases.
   - Accept: import ≤ 60 µs; four-member `IntEnum` ≤ 10 µs, `IntFlag` ≤ 15 µs, 60 members
     ≤ 80 µs; `E(1)`, `E['B']` and `E.A.value` no slower than today.
   - Status (awaiting build; on the P1.2 patches): `crates/builtins/src/stdlib/enum_.rs`
     (+ `enum_/`), registered with `register_port`; what stays Python is listed in
     docs/contracts/builtins.md ("`enum` (the first port)"). Test:
     `crates/builtins/tests/stdlib_enum_port.rs` (port against source, one report).
     Estimates, unmeasured: import ≈ 85 µs of enum's own time (13 Rust classes, 9
     enumerations through `EnumType`, the members file) plus `types`; class creation
     dominated by `type.__new__` and one protocol call per hook.
   - Depends on items 1–3. Effort XL; risk high.

## P2 — Engine cost of cold code

Independent of the ports; serves user code and the modules that stay Python.

1. **First execution of constant-heavy code.** `html/entities.py` takes 3.29 ms on its first
   execution and 0.11 ms on the second (CPython 0.19 ms); a 2,231-entry dict display compiled
   from a string runs in 0.09 ms, so the display is not the cost. Profile, then fix in the
   code loader (`crates/vm/src/import.rs`, the code cache of ADR 0033/0195) or constant
   materialization. Accept: ≤ 0.4 ms. JavaScript: the same check for a module with thousands
   of string literals.
2. **Regular expressions: native compiler, cheap first match.**
   - Today: `re.compile` runs `re._parser` and `re._compiler` in Python and hands a code list
     to `_sre`: 151 µs per pattern cold, 26 µs warm. The first match can cost milliseconds.
   - Design: `_sre.compile_source(pattern, flags)` parses Python's syntax in Rust and builds
     the engine program and `groupindex`. It declines for any pattern the Python parser would
     reject or warn about, so `PatternError` (`msg`, `pos`, `lineno`, `colno`) and the
     `FutureWarning`/`DeprecationWarning` cases stay the parser's until P3's `re` port takes
     them over. In `crates/regex`: the first matches of a pattern run in the portable tier
     without per-pattern Unicode tables; a faster tier is prepared only after the pattern has
     scanned enough input to pay for it.
   - Files: `crates/builtins/src/stdlib/sre.rs`, `sre/`, `crates/regex`. Until 3.3 ports `re`,
     an owned `lib/re/__init__.py` in the `lib/http/server.py` style (execute upstream, then
     route `_compile` through the native compiler while `_compiler.compile` is the standard
     one and `re.DEBUG` is unset) with its entry in `crates/vm/src/import/owned.rs`; 3.3
     removes both.
   - Tests: `test_re` (clean), `corpus/t6/py315_re`, a differential test compiling every
     pattern literal of `Lib/` both ways and comparing matches on generated inputs.
   - Accept: 23 cold compiles ≤ 0.3 ms (3.47 ms; CPython 0.63 ms); `textwrap.wrap` first call
     ≤ 100 µs (9.8 ms); second match of a simple pattern ≤ 1 µs (20.6 µs).
   - JavaScript: `new RegExp` and first `exec` share the tier policy; add the row.
   - Effort L; risk medium.
3. **First calls of Python functions.** Two to four times CPython (table above); where the
   time goes is not established. Profile `urlsplit`, `parsestr` and `json.dumps` first calls
   (`cargo x profile --what=steps`), then fix the largest fixed costs. Accept: each first-call
   row ≤ 1.2× CPython's.
4. **Library images: superseded for ported modules.** A prebuilt image of a module's state
   after its body ran (HANDOFF's T1 snapshot extended to the library) is no longer planned
   for anything P3 ports. It remains an option only for modules that stay Python after P3
   (the long tail: `argparse`, `dataclasses`, `typing`, `inspect`, `unittest`, `zipfile`, …)
   and for user packages, to be decided from T1's result.

## P3 — Ports

In priority order: PLB import and per-call cost first, then breadth of use. Each unit is one
commit. "Import" figures are the module's self time today and the target after the port. Rust
files are under `crates/builtins/src/stdlib/`; every unit also adds its line to `stdlib.rs`
and its `bench/micro/import_<module>.py` row, and runs `cargo x stdlib-surface` on its modules.
All depend on P1 items 1–3; further dependencies are named.

**3.1 `html`, `html.entities`.** Import 3,539 → ≤ 60 µs (http-server).
- Files: new `html.rs`. Tables are static data; the four dicts (`html5` 2,231 entries,
  `name2codepoint`, `codepoint2name`, `entitydefs`) are built once per interpreter.
- Functions: `escape`, `unescape` (the charref pattern through `_sre`; `_replace_charref`).
- Visible: the dicts are ordinary mutable dicts in upstream's insertion order.
- Tests: `test_html`. Effort S; risk low.
- Status: imports ported (`html_entities.rs`: the four dicts from generated static tables,
  no Python runs; `html_.rs`: module-level statements in Rust, `escape`, `unescape` and
  `_replace_charref` precompiled Python); Rust `escape`/`unescape` open.

**3.2 `collections`.** Import 322 → ≤ 60 µs; `namedtuple()` 21 → ≤ 5 µs. Waits for T5 (the
`stdlib/collections*` files have an owner this phase).
- Files: `collections.rs`, new `collections/{namedtuple.rs,counter.rs,chainmap.rs,user.rs}`.
- Rust classes: `Counter(dict)`, `ChainMap`, `UserDict`, `UserList`, `UserString`; the
  module re-exports `deque`, `defaultdict`, `OrderedDict`; `collections.abc` aliasing.
- `namedtuple`: the class is built in Rust. Its `__new__` stays a real function (programs
  assign `__new__.__defaults__` and `typing.NamedTuple` sets `__annotations__` on it): its
  code object is assembled from a per-arity template without parsing. `_make`, `_replace`,
  `_asdict`, `__repr__`, `__getnewargs__`, `_fields`, `_field_defaults`, `__match_args__`,
  field descriptors with their docstrings, `__module__` taken from the caller's frame.
- Precompiled Python: `Counter.elements` and the other generator-returning methods.
- Tests: `test_collections` (1 open), `test_userdict`, `test_userlist`, `test_userstring`,
  `test_typing` (`NamedTuple`), `corpus/t6/collections`.
- Status: import ported as members (`collections_.rs`: module-level statements in Rust, the
  classes and `namedtuple` precompiled Python, the lazy imports kept lazy); the Rust classes
  and the template-built `namedtuple` above are open.
- Accept as above; `Counter.update` ≤ CPython's (1.55×); `most_common` ≤ CPython's.
- Effort L; risk medium.

**3.3 `re`.** Import 1,011 → ≤ 50 µs (regex-redux and nearly every program). After P1 item 4
and P2 item 2.
- Files: new `re.rs`; `sre.rs` gains what `_compiler`/`_parser` did for valid patterns and
  the Rust parser now also produces the parser's errors and warnings.
- Members: `compile`, `search`, `match`, `fullmatch`, `split`, `findall`, `finditer`, `sub`,
  `subn`, `escape`, `purge`, `template` handling of `sub`, `RegexFlag` (an `IntFlag` built by
  the enum port) and its globals, `error`/`PatternError`, `Pattern`, `Match`, `Scanner`,
  `_cache`, `_cache2`, `_MAXCACHE`, `_MAXCACHE2`, `copyreg` registration of `Pattern`.
- `re._parser`, `re._compiler`, `re._constants` and `re._casefix` stay Python files, loaded
  only when a program imports them (`sre_parse` users); `re._compiler` as an attribute of
  `re` is an implementation import.
- Visible: every error message and position, warnings, the cache's size and eviction order,
  `re.DEBUG` output (produced by loading the Python compiler for that call).
- Tests: `test_re`, `corpus/t6/py315_re`, P2's differential test extended to invalid patterns.
- Accept as above; `re.sub`/`split`/`findall` module functions ≤ CPython's (1.2–1.3×).
- Effort L; risk medium.

**3.4 `_collections_abc`, `abc`, `types`, `io`, `stat`, `genericpath`, `posixpath`, `os`.**
Every start: 1.1 ms → ≤ 0.2 ms together.
- Files: new `collections_abc.rs`, `abc_py.rs`, `types_py.rs`, `io_py.rs`, `posixpath.rs`,
  `os.rs`; `stat` and `genericpath` in `posixpath.rs`.
- `_collections_abc`: the 26 ABCs with `ABCMeta`, their `__subclasshook__`s, `__slots__ =
  ()`, `__class_getitem__`, registrations in upstream's order, `_CallableGenericAlias`.
  Mixin methods (`Mapping.get`, `MutableMapping.update`, `Sequence.index`, `Set.__and__`, …)
  are Rust over protocol calls on the receiver. Precompiled Python: the generator mixins
  (`Sequence.__iter__`, `ItemsView.__iter__`, `Generator.close`, …), so `iter(obj)` is still
  a generator.
- `os`: everything `posix` exports, `_Environ` (a `MutableMapping`) with `environ` and
  `environb`, `getenv`, `makedirs`, `removedirs`, `renames`, the `exec*` and `spawn*`
  families, `popen` and `_wrap_close`, `fdopen`, `PathLike`, `fsencode`/`fsdecode`,
  `get_exec_path`, the `supports_*` sets, `__all__` as upstream computes it; `os.path` and
  `sys.modules['os.path']`. Precompiled Python: `walk`, `fwalk` (generators).
- `posixpath`: every function on `str`, `bytes` and `os.PathLike`; `os.stat`, `os.lstat`,
  `os.getcwd` and `os.environ` are read through module cells.
- Tests: `test_os` (3 open), `test_posixpath`, `test_genericpath`, `test_stat`, `test_abc`,
  `test_collections` (ABC classes), `test_types`, `test_io` (ABC registrations),
  `corpus/t6/abc`, `os_omitted_args`.
- Status: `types`, `abc`, `_collections_abc` ported (docs/contracts/builtins.md, "`types`,
  `abc`, `_collections_abc`"): `ABCMeta`/`ABC` native over `_abc`, module-level statements
  in Rust, every ABC class and mixin precompiled Python with the source's line numbers. The
  mixins stay Python, not Rust as planned above: they are protocol calls on a Python
  receiver either way, and Python keeps their tracebacks, `__code__` and subclass overrides
  identical; per-call speed of `isinstance(x, ABC)` is the `_abc` caches' (P4). `stat`,
  `genericpath`, `posixpath`, `os` ported the same way (module-level statements in Rust,
  functions and classes precompiled Python, `os`'s conditional definitions under upstream's
  own `if`s; `stat` runs no Python); `io` likewise (its ABCs precompiled over `_io`). The
  per-call targets (`os.environ.get`, `os.path.join` in Rust) are open.
- Accept: `x2 empty.py` − `x2 -S empty.py` ≤ 0.6 ms with 3.5 (2.0 ms); `os.environ.get`
  ≤ 60 ns (254 ns); `os.path.join` ≤ 60 ns before P4, ≤ 30 ns after (103 ns).
- Effort L; risk medium (everything imports these).

**3.5 `site`, `_sitebuiltins`.** Every start: 579 + 41 µs → ≤ 80 µs. After 3.4.
- Files: new `site.rs`.
- Design: `main()` and its steps (`abs_paths`, `removeduppaths`, `venv`, `addusersitepackages`,
  `addsitepackages`, `.pth` processing with its `exec` of import lines, `setquit`,
  `setcopyright`, `sethelper`, `enablerlcompleter`, `execsitecustomize`,
  `execusercustomize`) in Rust, with the module's public functions and variables
  (`ENABLE_USER_SITE`, `USER_SITE`, `USER_BASE`, `PREFIXES`, `getsitepackages`, `addsitedir`,
  …). `sitecustomize` and `usercustomize` are still imported through the import system.
  Precompiled Python: the interactive hook (`register_readline`).
- Tests: `test_site`, `test_venv`, `test_cmd_line` (`-S`, `-s`, `-I`), `crates/cli/tests`
  start-up cases.
- Status: the module is ported as members (`site_.rs`: the module body in Rust, functions
  and `StartupState` precompiled, `main()` still the source's Python and called by the
  port); `main()`'s steps in Rust are open.
- Accept: with 3.4, an empty script starts in the time `-S` takes today plus ≤ 0.3 ms.
- Coordinate with T1 (`local://startup.md`). Effort M; risk medium.

**3.6 `email`, leaf modules.** Import 1,157 → ≤ 150 µs (http-server).
- Modules: `email.errors`, `charset`, `base64mime`, `quoprimime`, `encoders`,
  `_encoded_words`, `_parseaddr`, `header`, `utils`.
- Files: new `email/{mod.rs,errors.rs,charset.rs,codecs.rs,header.rs,parseaddr.rs,utils.rs}`.
- Visible: the defect and exception classes, `Charset` and `Header` (subclassable, their
  private attributes), module tables (`CHARSETS`, `ALIASES`, `CODEC_MAP` are mutable and
  consulted on every call), `utils.formatdate`/`format_datetime`/`parsedate_to_datetime`
  results (they create `datetime` objects only when the API returns one), `make_msgid`'s
  use of `random` and `socket.getfqdn` through module cells.
- Tests: `test_email` (1 open), `test_email.test_utils`, `test_email.test__encoded_words`.
- Effort L; risk medium.

**3.7 `email`, messages and parsing.** Import 740 → ≤ 100 µs; `parsestr` first call 262 →
≤ 15 µs. After 3.6.
- Modules: `email`, `email._policybase`, `message`, `iterators`, `feedparser`, `parser`.
- Files: `email/{policybase.rs,message.rs,feedparser.rs,parser.rs}`; removes
  `lib/email/parser.py`.
- Rust classes: `_PolicyBase`, `Policy` (an ABC), `Compat32` and the `compat32` instance;
  `Message`, `MIMEPart`, `EmailMessage`; `FeedParser`, `BytesFeedParser`, `BufferedSubFile`;
  `Parser`, `HeaderParser`, `BytesParser`, `BytesHeaderParser`.
- Visible: policy hooks called through the protocol (`header_fetch_parse`,
  `header_store_parse`, `header_source_parse`, `fold`, `handle_defect`, `register_defect`);
  `Message._headers`, `_payload`, `_charset`, `_unixfrom`, `defects`, `preamble`, `epilogue`;
  the parser as a push state machine with the generator's exact defect and boundary behavior;
  `email.policy`, `headerregistry`, `contentmanager` and `generator` stay Python and subclass
  or call these.
- Precompiled Python: `Message.walk`, `iterators.*` (generators).
- Tests: `test_email` (all of it), `test_httplib` header cases.
- Effort L; risk medium–high (`FeedParser` is the hardest part).

**3.8 `urllib.parse`.** Import 457 → ≤ 60 µs; 4 µs a request → ≤ 0.5 µs. After 3.2.
- Files: new `urllib/{mod.rs,parse.rs}`.
- Members: `urlsplit`, `urlparse`, `urlunsplit`, `urlunparse`, `urljoin`, `urldefrag`,
  `quote*`, `unquote*`, `urlencode`, `parse_qs`, `parse_qsl`, `clear_cache`, the result
  classes (namedtuple bases with the `_ResultMixin*` and `_NetlocResultMixin*` mixins, their
  `encode`/`decode`, `geturl`, `hostname`, `port`, `username`, `password`), the deprecated
  `split*` and `unwrap` helpers, `Quoter`, the `uses_*` lists and `scheme_chars` (mutable,
  consulted on every call).
- Tests: `test_urlparse`, `test_urllib`.
- Accept: `urlsplit` first call ≤ 2 µs (31.7 µs), warm ≤ today's 0.10 µs.
- Effort M; risk medium.

**3.9 `http`, `http.client`.** Import 891 → ≤ 120 µs, and `ssl`/`_ssl` (4.7 ms) are no longer
loaded for plain HTTP; client Python 11 µs a request → ≤ 2 µs. After P1 item 4, 3.7, 3.8.
- Files: new `http/{mod.rs,status.rs,client.rs}`; removes `lib/http/client.py`; `http.rs`
  (`_x2_http`) is absorbed.
- Rust classes: `HTTPStatus`, `HTTPMethod` (enums); `HTTPMessage(email.message.Message)`;
  `HTTPResponse(io.BufferedIOBase)`; `HTTPConnection`; `HTTPSConnection` (defined when the
  build has `_ssl`; `ssl` is imported when one is constructed); the `HTTPException` tree.
- Visible: `debuglevel`, `default_port`, `auto_open`, `response_class`, `_http_vsn*` as class
  attributes; `putrequest`/`putheader`/`endheaders`/`send`/`request`/`getresponse`/`connect`/
  `close`/`set_tunnel` each reached through the protocol; `_create_connection` (a patchable
  instance attribute); the validators (`_is_legal_header_name`, `_is_illegal_header_value`)
  and limits (`_MAXLINE`, `_MAXHEADERS`) as patchable module attributes; audit events
  `http.client.connect` and `http.client.send`; `HTTPResponse` as a file object (`read`,
  `read1`, `readinto`, `readline`, `peek`, `fileno`, `isclosed`, chunked decoding).
- Tests: `test_httplib`, `test_http_cookiejar`, `test_urllib2_localnet`, `test_xmlrpc`.
- Effort L; risk medium–high.
- Status: `http.client` ported (members; natives for `parse_headers` and the request path,
  `ssl` lazy, `_x2_http` and `lib/http/client.py` removed; ADR 0228); the response natives
  (slower than the compiled source until natives' attribute loads get cheaper) and `http`
  (the enums) open.

**3.10 `socketserver`, `http.server`.** Import 400 → ≤ 100 µs, and `html`, `mimetypes`,
`shutil`, `datetime` and `email.utils` are not loaded to serve; server Python 7 µs a request →
≤ 2 µs. After 3.9.
- Files: new `socketserver.rs`, `http/server.rs`; removes `lib/http/server.py`.
- Rust classes: `BaseServer`, `TCPServer`, `UDPServer`, the Unix servers, `ForkingMixIn`,
  `ThreadingMixIn`, the combined servers, `_Threads`, `_NoThreads`, `BaseRequestHandler`,
  `StreamRequestHandler`, `DatagramRequestHandler`, `_SocketWriter`; `HTTPServer`,
  `ThreadingHTTPServer`, `HTTPSServer`, `ThreadingHTTPSServer`, `BaseHTTPRequestHandler`,
  `SimpleHTTPRequestHandler`.
- Visible: `do_<METHOD>` found by `getattr` per request; `handle`, `handle_one_request`,
  `parse_request`, `send_error`, `send_response`, `send_response_only`, `send_header`,
  `end_headers`, `flush_headers`, `log_request`, `log_error`, `log_message`,
  `version_string`, `date_time_string`, `address_string`, `setup`, `finish`, and the server's
  `verify_request`, `process_request`, `handle_error`, `handle_timeout`, `service_actions`,
  `server_bind`, `server_activate`, `get_request`, `shutdown_request`, `close_request`,
  `finish_request`, each through the protocol; class attributes (`protocol_version`,
  `server_version`, `sys_version`, `error_message_format`, `error_content_type`,
  `default_request_version`, `MessageClass`, `responses`, `rbufsize`, `wbufsize`, `timeout`,
  `disable_nagle_algorithm`, `allow_reuse_address`, `request_queue_size`, `daemon_threads`,
  `block_on_close`); instance attributes (`rfile`, `wfile`, `headers`, `command`, `path`,
  `request_version`, `requestline`, `raw_requestline`, `close_connection`,
  `_headers_buffer`); the log line's text on `sys.stderr`; `python -m http.server`.
- Tests: `test_socketserver`, `test_httpservers` (times out today in `test_http_client`),
  `test_wsgiref`, `test_xmlrpc`, `test_logging` (socket handlers).
- Effort L; risk medium–high.
- Status: ported (members; natives for `BaseHTTPRequestHandler`'s per-request methods;
  `html`, `mimetypes`, `shutil`, `datetime` lazy; `lib/http/server.py` removed; ADR 0228);
  `socketserver`'s natives (no faster than the compiled source yet) open.

**3.11 `tempfile`.** Import 190 → ≤ 60 µs, and `shutil`, `random`, `fnmatch` and the
compression modules (2.3 ms) are not loaded. Needed by 3.12, whose `addbase` subclasses
`_TemporaryFileWrapper`.
- Files: new `tempfile.rs`.
- Rust classes: `_RandomNameSequence`, `_TemporaryFileCloser`, `_TemporaryFileWrapper`,
  `SpooledTemporaryFile`, `TemporaryDirectory`; functions `mkstemp`, `mkdtemp`, `mktemp`,
  `gettempdir`, `gettempprefix`, `NamedTemporaryFile`, `TemporaryFile`, and the `b` variants.
- Visible: `tempdir` and `template` (patchable), candidate-directory order and its use of
  `os.environ`, names drawn from the native generator with upstream's alphabet and length
  unless a program replaced `tempfile._Random`, `ResourceWarning`s and finalizers,
  `_TemporaryFileWrapper.__getattr__` delegation and caching.
- Precompiled Python: the three generator helpers.
- Tests: `test_tempfile` (2 open). Effort M; risk medium.
- Status (awaiting build): `shutil` and `tempfile` ported (docs/contracts/builtins.md,
  "`shutil`", "`tempfile`"): the module bodies run in Rust, the functions and classes are the
  source's in members files, `_RandomNameSequence` is Rust. `import tempfile` loads neither
  the compression modules nor `random`; `shutil` and `fnmatch` still load (members read them
  as globals).

**3.12 `urllib.request`, `urllib.error`, `urllib.response`.** Import 597 → ≤ 120 µs; 8 µs a
request → ≤ 2 µs. After 3.8, 3.9, 3.11.
- Files: `urllib/{request.rs,error.rs,response.rs}`; removes `lib/urllib/request.py`.
- Rust classes: `Request`, `OpenerDirector`, `BaseHandler` and every handler class,
  the password managers, `AbstractBasicAuthHandler`, `AbstractDigestAuthHandler`,
  `URLError`, `HTTPError`, `ContentTooShortError`, `addbase`, `addclosehook`, `addinfo`,
  `addinfourl`; functions `urlopen`, `install_opener`, `build_opener`, `urlretrieve`,
  `urlcleanup`, `pathname2url`, `url2pathname`, `getproxies*`, `proxy_bypass*`.
- Visible: handlers are found by method name (`<scheme>_open`, `<scheme>_request`,
  `<scheme>_response`, `http_error_<code>`) by scanning `dir(handler)` as upstream does, in
  `handler_order`; `_opener` (patchable global); `Request` attributes and header dicts;
  audit event `urllib.Request`; environment proxies read per call.
- Precompiled Python (rare paths, listed for later conversion): `FTPHandler`,
  `CacheFTPHandler`, `ftpwrapper`, digest authentication, `DataHandler`, the macOS and
  registry proxy readers.
- Tests: `test_urllib`, `test_urllib2`, `test_urllib2_localnet`, `test_urllib_response`,
  `test_robotparser`.
- Effort L; risk medium.
- Status: `urllib.request` ported as members (module-level statements in Rust, `ssl` and the
  implementation imports lazy, `lib/urllib/request.py` removed); its Rust classes and
  `urllib.error`/`urllib.response` open.

**3.13 `socket` (the Python layer), `selectors`.** Import 1,510 → ≤ 120 µs; 16 µs of wrapper
code a connection → ≤ 4 µs. After P1 item 4. Waits for T6 (`stdlib/socket*`, `select*`).
- Files: `socket/` (new `python_layer.rs`), new `selectors.rs`.
- Rust classes: `socket.socket(_socket.socket)` (`accept`, `makefile`, `dup`, `detach`,
  `sendfile`, `close` with its I/O reference count, `family` and `type` as enums,
  `__enter__`/`__exit__`, `__repr__`, `__getstate__`), `SocketIO`, the four enums built by
  `_convert_`, `create_connection`, `create_server`, `has_dualstack_ipv6`, `getfqdn`,
  `getaddrinfo` (enum conversion per result), `socketpair`, `fromfd`, `send_fds`, `recv_fds`;
  `BaseSelector`, `_BaseSelectorImpl`, `SelectSelector`, `PollSelector`, `KqueueSelector`
  (and `EpollSelector`, `DevpollSelector` where the platform has them), `DefaultSelector`,
  `SelectorKey`, `_SelectorMapping`.
- Visible: `socket.socket` subclasses (asyncio's `TransportSocket`, `ssl.SSLSocket`),
  `create_connection`'s error aggregation and `all_errors`, selector `register`/`modify`/
  `unregister`/`select`/`get_map` through the protocol.
- Tests: `test_socket`, `test_selectors`, `test_ssl` (socket wrapping), `corpus/t6/socket_mod`,
  `select_mod`.
- Effort L; risk medium.
- Status (awaiting build): `selectors` ported (docs/contracts/builtins.md, "`selectors`"): the
  module body runs in Rust and every function and class is the source's in a members file; the
  classes stay Python, not Rust as planned above. `import subprocess` is ported the same way,
  with `locale` an implementation import. `socket` and `ssl` stay their sources: their import
  time is `enum`'s `_convert_` and `_ssl`, which a port of the module body does not reduce
  (measured: no gain without the JIT, and the port's native `_convert_` filters let the JIT
  trace the conversion loops at import).
- Status (awaiting build): `encodings.aliases` ported as data (docs/contracts/builtins.md,
  "`encodings.aliases`"): its dict is built from a static table, for every first
  `codecs.lookup` of a codec not yet loaded.

**3.14 `threading`, `queue`.** Import 387 → ≤ 80 µs; `Event`/`Condition` round 845 → ≤ 300 ns.
Waits for T6 (`stdlib/thread.rs`); owner PoolsPickleGil.
- Files: `thread.rs` (a native wait queue), new `threading.rs`, `queue.rs`.
- Rust classes: `Thread`, `Timer`, `_MainThread`, `_DummyThread`, `Condition`, `Semaphore`,
  `BoundedSemaphore`, `Event`, `Barrier`, `BrokenBarrierError`, `ExceptHookArgs`; `Queue`,
  `LifoQueue`, `PriorityQueue` (their `_init`, `_qsize`, `_put`, `_get` through the protocol).
- Visible: `Thread.run` and `__init__` overrides, `_target`/`_args`/`_kwargs`, `name`,
  `daemon`, `ident`, `native_id`, `excepthook`, `settrace`/`setprofile` hooks and their
  `_all_threads` forms, `main_thread`, `enumerate` order, `_shutdown` and
  `_register_atexit`, fork handlers; `Condition` over a user-supplied lock.
- Tests: `test_threading` (times out today), `test_threading_local`, `test_queue`,
  `test_thread`, `corpus/t6/threading_mod`.
- Effort L; risk high (shutdown and fork ordering).
- Status: stage 1 landed as a port of both modules: the four synchronisation classes and the
  three queues in Rust, every other member precompiled from upstream
  (`crates/cli/tests/threading_port.rs` compares each case with the source). Stage 2 ported
  `_weakrefset` (3.21's `WeakSet`, precompiled, `GenericAlias` native), so `threading` no
  longer imports `types`, and pools the value stacks of ended threads (`Thread`
  start and join no longer map and unmap 16 MiB). Measured, not ported: executing the whole
  upstream class and function body of `threading` costs 41.5 µs, so `Thread`, `Timer`,
  `Barrier` and the module functions stay precompiled; `time`'s import is libc's first
  `tzset` (≈ 200 µs of it `notify_register_check`), which CPython pays at every start-up.
  `Condition.wait` keeps upstream's per-waiter `_thread.lock`, which already parks natively
  on its address, so `_waiters` stays what subclasses and gh-92530's recovery see.
  Then the four synchronisation classes and the three queues went back to the precompiled
  upstream source: once traces inline `with` through Python managers, the `_thread` lock
  family's trace bodies and bound builtin methods, the traced upstream `Event`+`Condition`
  round costs 200 ns against 409–429 ns for the Rust classes (CPython 591), and the queues'
  `put`/`get` 260–310 ns against 335–365 ns. Not done: running a ported method's upstream
  body in traces behind the native ("twins": precompiled per class, its frames hidden from
  tracebacks, `f_back`, `sys._getframe`, tracing and monitoring, warnings, logging,
  faulthandler and signal handlers). A PLB pool run makes about 43 `Event`/`Condition`
  rounds (`snp_pool`: 43 `Event.set`, 43 `Condition.wait`, 86 `Condition.__enter__`), so even
  200 ns a round saves 9 µs, against that cost and the frame-visibility risk.

**3.15 `concurrent.futures`.** Import 378 → ≤ 60 µs, and `logging` (1.0 ms plus `traceback`,
`string`, …) is not loaded; `submit` + `result` ≤ CPython's. After 3.14; owner PoolsPickleGil.
- Files: new `concurrent/{mod.rs,base.rs,thread.rs}`.
- Rust classes: `Future`, `Executor`, the waiters, `ThreadPoolExecutor`, `_WorkItem`,
  `WorkerContext`, the error classes; `wait`. The package's lazy attributes
  (`ProcessPoolExecutor`, `InterpreterPoolExecutor`) through module `__getattr__` as upstream.
  `LOGGER` is an implementation import of `logging`, created on first use.
- Precompiled Python: `as_completed`, `Executor.map`'s result iterator (generators).
- `concurrent.futures.process` stays Python until 3.17.
- Tests: `test_concurrent_futures`, `test_asyncio` (`run_in_executor`).
- Effort M; risk medium.

**3.16 `multiprocessing`: process, context, util, reduction, fork start.** Owner
PoolsPickleGil. Import of `from multiprocessing import Pool` and what `Pool()` needs: 13 ms and
111 modules → ≤ 1 ms with none of `traceback`, `subprocess`, `runpy`, `tempfile`, `shutil`,
`logging`.
- Modules: `multiprocessing`, `.process`, `.context`, `.util`, `.reduction`, `.popen_fork`,
  `.spawn`, `.resource_tracker`.
- Files: `multiprocessing.rs`, new `multiprocessing/{process.rs,context.rs,util.rs,reduction.rs,popen.rs,spawn.rs}`;
  removes `lib/multiprocessing/{context,reduction}.py`. `-X mp_start_method` (ADR 0169) moves
  into `context.rs`.
- Visible: `Process.run` and `__init__` overrides, `_bootstrap`'s order (after-fork
  registry, `util._finalizer_registry`, `_exit_function`), `Finalize` priorities,
  `register_after_fork`, `ForkingPickler` and its `register`, `current_process`,
  `parent_process`, `active_children`, the context classes and `get_context`,
  `set_start_method` rules, the spawn command line and the child's `_main`.
- A spawned worker's bootstrap imports no Python library module: ≤ 2 ms (16 ms).
- Tests: `test_multiprocessing_fork`, `_forkserver`, `_spawn` (time out today in
  `test_large_fd_transfer`), `test_multiprocessing_main_handling`,
  `corpus/t6/multiprocessing_mod`, `crates/cli/tests/mp_start_method.rs`.
- Effort L; risk high.

**3.17 `multiprocessing`: connection, queues, synchronize, pool; `concurrent.futures.process`.**
Owner PoolsPickleGil. After 3.14–3.16.
- Files: `multiprocessing/{connection.rs,queues.rs,synchronize.rs,pool.rs}`,
  `concurrent/process.rs`; removes `lib/multiprocessing/connection.py`.
- Rust classes: `Connection`, `Listener`, `Client`, `Pipe`, `wait`; `Queue`, `JoinableQueue`,
  `SimpleQueue`; `SemLock` and the six primitives; `Pool`, `ThreadPool`, `ApplyResult`,
  `MapResult`, `IMapIterator`, `IMapUnorderedIterator`, `RemoteTraceback`,
  `ExceptionWithTraceback`, `MaybeEncodingError`; `ProcessPoolExecutor`.
- Design: the worker loop and the three handler threads run in Rust and hold the GIL only
  around the user's function, the pickler's calls into user `__reduce__` methods and
  callbacks; task batches are pickled natively.
- Visible: `Pool` method results and their ordering, `maxtasksperchild`, `initializer`,
  worker replacement, error transport (`RemoteTraceback` text), `terminate`/`close`/`join`
  states and their messages, `Pool.Process` and `_wrap_exception`.
- Tests: the three `test_multiprocessing_*`, `test_concurrent_futures` (process pools).
- Accept: `pool16.py` ≤ 30 ms (62.5 ms; the forks are 10 ms); 1,000 round trips through
  `Pool(1)` ≤ 50 ms (195–270 ms; CPython 61–71 ms); knucleotide and spectral-norm −15 ms each.
- Effort XL (two commits: connection/queues/synchronize, then pool); risk high.
- Status: `multiprocessing.pool` is ported with its members precompiled and `traceback` an
  implementation import (`ExceptionWithTraceback` in Rust), which takes `traceback` (4.6 ms on
  HEAD) out of `Pool()`'s imports.

**3.18 `logging`.** Import 1,033 → ≤ 100 µs; a record to a `StreamHandler` 2.8 → ≤ 0.8 µs.
- Files: new `logging/{mod.rs,record.rs,logger.rs,handler.rs,formatter.rs}`.
  `logging.handlers` and `logging.config` stay Python and subclass these.
- Rust classes: `LogRecord`, `PercentStyle`, `StrFormatStyle`, `StringTemplateStyle`,
  `Formatter`, `BufferingFormatter`, `Filter`, `Filterer`, `Handler`, `StreamHandler`,
  `FileHandler`, `_StderrHandler`, `NullHandler`, `PlaceHolder`, `Manager`, `Logger`,
  `RootLogger`, `LoggerAdapter`, and the module functions.
- Visible (extension points): `setLoggerClass`, `setLogRecordFactory`, `Manager.loggerClass`
  and `logRecordFactory`; `Logger.makeRecord`, `handle`, `callHandlers`, `findCaller`,
  `isEnabledFor`, `_log`, `filter`; `Handler.emit`, `handle`, `format`, `flush`, `close`,
  `handleError`, `createLock`, `acquire`, `release`, `setFormatter`; `Formatter.format`,
  `formatTime`, `formatException`, `formatStack`, `formatMessage`, `usesTime`, `converter`,
  `default_time_format`, `default_msec_format`; callable filters; `LoggerAdapter.process`;
  module flags (`raiseExceptions`, `logThreads`, `logProcesses`, `logMultiprocessing`,
  `logAsyncioTasks`, `lastResort`, `root`, `_levelToName`, `_nameToLevel`, `_lock`,
  `_handlers`, `_handlerList`); `stacklevel` and `findCaller` name the same user line (there
  are no library frames to skip, `_srcfile` stays for programs that read it);
  `LogRecord.__dict__` as the formatting mapping, with every attribute; `shutdown` at exit and
  the fork handlers; `captureWarnings`.
- `traceback`, `string`, `weakref` and `warnings` are implementation imports
  (`formatException` loads `traceback` when a record has `exc_info`).
- Tests: `test_logging` (times out today in defaults at
  `ConfigDictTest.test_config_queue_handler`), `test_concurrent_futures` log capture,
  `test_unittest` (`assertLogs`).
- Effort L; risk high (every attribute is public).

**3.19 `asyncio`: the loop.** Import of the package 3,558 µs, 25.8 ms with what it imports →
≤ 1.5 ms in total; `sleep(0)` and `gather` ≤ CPython's (1.17×, 1.35×). After 3.13–3.15.
- Modules: `asyncio`, `.events`, `.base_events`, `.selector_events`, `.unix_events`,
  `.futures`, `.tasks`, `.coroutines`, `.runners`, `.exceptions`, `.constants`,
  `.format_helpers`, `.base_futures`, `.base_tasks`, `.transports`, `.protocols`, `.trsock`,
  `.log`, `.mixins`, `.threads`, `.timeouts`, `.locks`, `.queues`, `.taskgroups`,
  `.staggered`, `.graph`.
- Files: `asyncio.rs` (`_asyncio` stays), new `asyncio/{events.rs,base_events.rs,selector_events.rs,unix_events.rs,transports.rs,sync.rs,members.py}`.
- Rust: `Handle`, `TimerHandle`, the ready queue and timer heap (`_run_once`, `call_soon`,
  `call_later`, `call_at`, `call_soon_threadsafe`, `run_forever`, `run_until_complete`,
  `stop`, `close`), selector registration and the socket transports' read and write paths,
  the abstract classes, `Runner`, the policy classes.
- Precompiled Python: every coroutine function and async generator (`create_connection`,
  `sock_*`, `start_server`, `sleep`, `wait`, `wait_for`, `gather`'s helpers, `Lock.acquire`,
  `Queue.get`/`put`, `TaskGroup.__aenter__`/`__aexit__`, `timeout`), so
  `inspect.iscoroutinefunction` and coroutine objects are unchanged.
- `asyncio.streams`, `subprocess`, `base_subprocess`, `sslproto` and the Windows modules stay
  Python files loaded on first use through the package's `__getattr__`; their names in
  `asyncio.__all__` resolve the same way. `inspect`, `subprocess`, `ssl`, `logging`,
  `traceback`, `signal`'s enums are implementation imports.
- Visible: custom loops and policies (`AbstractEventLoop` subclasses such as uvloop's shape),
  `loop.set_debug`, slow-callback warnings, exception handlers and their context dicts,
  `Handle.cancel`/`cancelled`/`when`, task factories, `get_running_loop` state shared with
  `_asyncio`.
- Tests: `test_asyncio` (26 open), `corpus/t6/asyncio_native`.
- Accept: coro-prime-sieve −22 ms.
- Effort XL (commits: events and the loop core; selector and Unix loops; locks, queues,
  task groups and timeouts); risk high.

**3.20 `textwrap`.** Import 1,332 → ≤ 40 µs (its patterns become native matchers);
`wrap` first call 9.8 ms → ≤ 20 µs.
- Files: new `textwrap.rs`. Rust class `TextWrapper`; `wrap`, `fill`, `shorten`, `dedent`,
  `indent`.
- Visible: `TextWrapper`'s class attributes are patterns programs replace (`wordsep_re`,
  `wordsep_simple_re`, `sentence_end_re`, `unicode_whitespace_trans`): they are real
  `re.Pattern` objects, and a replaced one is used through the protocol; `_split`,
  `_split_chunks`, `_munge_whitespace`, `_fix_sentence_endings`, `_handle_long_word`,
  `_wrap_chunks` are overridable steps.
- Tests: `test_textwrap`, `test_argparse` (help formatting). After 3.3. Effort S; risk low.

**3.21 `functools`, `operator`, `keyword`, `reprlib`, `copyreg`, `weakref`, `_weakrefset`,
`contextlib`.** Import 1,841 → ≤ 200 µs together (imported by nearly everything).
- Files: `functools.rs`, `operator.rs`, new `keyword.rs`, `reprlib.rs`, `copyreg.rs`,
  `weakref_py.rs`, `contextlib.rs`.
- Rust: `partial`, `partialmethod`, `cached_property`, `singledispatchmethod`, `wraps`,
  `update_wrapper`, `total_ordering`, `cmp_to_key`, `lru_cache`, `cache`, `reduce`;
  `operator` as `_operator`'s names; `Repr`, `recursive_repr`; `copyreg`'s tables and
  functions; `WeakValueDictionary`, `WeakKeyDictionary`, `WeakSet`, `WeakMethod`, `finalize`,
  `KeyedRef`; `AbstractContextManager`, `ContextDecorator`, `ExitStack`, `AsyncExitStack`,
  `closing`, `suppress`, `redirect_stdout`, `redirect_stderr`, `chdir`, `nullcontext`,
  `_GeneratorContextManager`.
- Precompiled Python: `singledispatch` (its wrapper is a function with attributes),
  `contextmanager`/`asynccontextmanager` (their `helper` is a function programs introspect),
  `total_ordering`'s generated comparison functions, generator-returning methods.
- Tests: `test_functools` (5 open), `test_operator`, `test_reprlib`, `test_copyreg`,
  `test_weakref`, `test_weakset`, `test_contextlib`, `test_contextlib_async`.
- Status: `functools`, `operator`, `keyword`, `reprlib` imports ported (`functools_.rs`,
  `operator_.rs`, `keyword_.rs`, `reprlib_.rs`: module-level statements and the native
  modules' names in Rust, the rest precompiled Python; `operator` and `keyword` run no
  Python); `copyreg`, `weakref`, `contextlib` the same way (`_weakrefset` by
  PoolsPickleGil); the Rust classes above are open.
- Accept: `lru_cache` hit ≤ 20 ns (43 ns), `with suppress(...)` + `ExitStack` ≤ CPython's.
- Effort L; risk medium.

**3.22 `json`.** Import 684 → ≤ 50 µs (json-serde, and `Pool`). The owned Python package
(ADR 0165) becomes Rust: `JSONDecoder`, `JSONEncoder` (subclassable: `default`, `encode`,
`iterencode`, `decode`, `raw_decode`, the hook attributes), `JSONDecodeError`, `dump`,
`dumps`, `load`, `loads`, `detect_encoding`. Files: `json.rs`, `json/`; removes `lib/json/`.
`json.tool` stays Python. Tests: `test_json`, `corpus/t6/json_mod`. Accept: `json.dumps`
first call ≤ 2 µs (24.9 µs); warm no slower. Effort M; risk low.

**3.23 `codecs`, `encodings`.** Import 951 → ≤ 80 µs (json-serde reads its input through
`codecs.open`). `codecs.py`'s classes (`Codec`, `IncrementalEncoder`/`Decoder` and their
buffered forms, `StreamWriter`, `StreamReader`, `StreamReaderWriter`, `StreamRecoder`,
`CodecInfo`) and functions; `encodings.search_function`, `normalize_encoding`,
`aliases.aliases` (a mutable dict consulted per lookup), and the codec modules for UTF-8,
UTF-8-sig, ASCII, Latin-1, UTF-16 and UTF-32 as ports; other `encodings.*` stay Python.
Precompiled Python: `iterencode`, `iterdecode`. Files: `codecs.rs`, new `encodings.rs`. Tests:
`test_codecs`, `test_codeccallbacks`, `test_codecencodings_*`. Effort M; risk medium.

**3.24 `datetime`.** The largest warm gap: arithmetic 23–77× CPython, `now()` 9×; import
3,333 → ≤ 100 µs.
- Files: `datetime.rs`, new `datetime/`, `crates/capi` (the datetime C API).
- Native types: `date`, `time`, `datetime`, `timedelta`, `timezone`, `tzinfo` with CPython's
  packed layouts; `tzinfo` subclasses and `strftime` hooks call Python as CPython's C does.
  `_pydatetime` stays importable and separate.
- Visible: subclasses (`__new__` signatures, `__reduce_ex__` bytes for protocols 0–5,
  `fold`), `repr`/`str`/`isoformat`/`__format__`, `hash`, mixed-type comparison results,
  overflow messages, `PyDateTime_CAPI` and `capi::datetime_fields` (pandas reads `_year`).
- Tests: `test_datetime` (1,160 run, 1 open), `test_zoneinfo` (279), `test_strptime`,
  `test_email`, `capi/tests/t_tzinfo.c`, `corpus/t6/py315_datetime`.
- Accept: `dt + td` ≤ 30 ns (1,858 ns), `now()` ≤ 250 ns (3.1 µs).
- Needs no kit (these are C types in CPython). Effort XL (commits: `timedelta`, `date`,
  `time`, `datetime`, C API); risk high.
- Status: written, awaiting integration (ADR 0219). `crates/builtins/src/stdlib/datetime.rs`
  and `datetime/{delta,date,timeofday,moment,zone,iso,text}.rs` port `_datetimemodule.c`;
  state is packed into leading instance fields (`capi::datetime_fields`, which the C API
  reads). HEAD (Nov 30): `dt + td` 2,316 ns, `now()` 3,373 ns, `import _datetime` 2.8 ms
  self. Typed entries exist on the binary special methods, but the trace recorder inlines
  only Python special methods and steps native ones through `CALLG`, so the 30 ns target in
  traces needs the recorder to call a native special method's typed entry (JIT owner).

**3.25 Second wave, by measured import cost.** One unit each, same template; to be detailed
when the first wave has landed: `ssl` (1,074 µs; mostly enums, so P1 item 4 comes first) and
deferring `_ssl`'s 3.7 ms of OpenSSL loading to first use; `traceback` (409) with `linecache`,
`tokenize`, `token`, `codeop`; `inspect` (815) with `dis`, `opcode`, `ast`; `signal` (482),
`ipaddress` (495), `pathlib` (409), `shutil` (330), `subprocess` (296), `locale` (304),
`random` (249), `pickle` (259; owner PoolsPickleGil), `mimetypes` (205), `base64`, `fnmatch`,
`string`, `heapq`, `bisect`, `hashlib`, `struct`, `warnings`, `importlib` (420; with T1),
`dataclasses`, `typing`, `argparse`, `compression.zstd` (1,462; its three enums).

**Expected on PLB**, from the self times above minus the native modules' own cost:

| Program | After units | Saving |
|---|---|---|
| every program | 3.4, 3.5 | −1.5 ms |
| http-server | P1.4, 3.1–3.3, 3.6–3.13, 3.15 | imports 32.9 → about 8 ms (−25 ms); requests −15 ms |
| coro-prime-sieve | P1.4, 3.3, 3.13–3.15, 3.19 | −22 ms |
| knucleotide, spectral-norm | 3.14–3.17 | −15 ms each from imports, more from the pool loop |
| regex-redux | P1.4, 3.3 | −2 ms |
| json-serde | 3.22, 3.23 | −1 ms |

What remains in the http-server set after these is the second wave (`ipaddress`, `tokenize`,
`mimetypes`, `random`, `importlib`, `pathlib`, …) wherever a program still imports it itself.

## P4 — Natives called from compiled code

The JIT files of this phase (`crates/jit/src/record/`, `crates/jit/src/helpers/`) have other
owners while HANDOFF's T3–T5 are open; schedule it after them.

1. **Leaf declarations.**
   - Design: `MethodDef::as_leaf()` states that the boxed body runs no Python, inspects no
     frame and does not release the GIL. The recorder then calls the body itself through the
     `trace_native_direct` path, publishing `pc` only if the definition allocates or raises,
     and such a call no longer counts toward `mostly fallback`. A ported method qualifies on
     receivers whose type the protocol cache proves unmodified (a guard on the type version).
   - Files: `crates/objects/src/typeobj.rs`, `crates/jit/src/record/calls.rs`,
     `crates/jit/src/record/calls/emit.rs`, `crates/jit/src/helpers/natives.rs`, the baseline
     tier's call path, `docs/contracts/jit.md` (call shapes), `docs/contracts/jit-ir.md`, an ADR.
   - Tests: `jit_trace_shapes.rs` per declared native; a leaf that raises, one that allocates
     under GC pressure, one whose argument guard fails mid-loop, a ported method whose class
     gains an override mid-loop.
   - Accept: loops over `zlib.crc32`, `binascii.hexlify`, `Struct.pack`, `operator.index`,
     `os.fspath`, `time.perf_counter` are compiled; call overhead ≤ 5 ns (13–16 ns for `CALLG`).
   - Effort M; risk medium (a wrong declaration is a miscompile).
   - Status (awaiting build; ADR 0223): `MethodDef::as_leaf(SigEffects)` and its call-table
     row (`helpers::typed::leaf`, the `trace_leaf` trampoline over the boxed body), recorded
     at native calls after the typed path (`record/calls/declared.rs`). Also native special methods: operators whose first acting protocol step is a
     native method with a typed entry over two `Value`s or a leaf body
     (`vm::dunder::native_operator_step`), and native `__len__`/`__getitem__`, are called
     directly under type guards; `NotImplemented` exits before the instruction. Tests:
     `crates/cli/tests/jit_native_leaves.rs` over `_x2.leaf_check`/`leaf_pair`/`LeafBox`.
     `#[native(py, open)]` members take `#[native(leaf)]`. The families of the acceptance
     list are item 2's declarations (`operator.index` and `os.fspath` call `__index__` and
     `__fspath__`, so only their exact-type paths can be leaves); the baseline tier keeps its
     generic native call for leaves.
2. **Declare the existing natives, by family, in order of use.** One commit per family; each
   native gets an intrinsic, a sig, a leaf declaration or a reason.

   | Family | Files | Today |
   |---|---|---|
   | `time`, `posix` without blocking calls (`fspath`, `getpid`, `_path_*`) | `stdlib/time.rs`, `stdlib/posix/` | no trace |
   | `math` beyond the IR set (`gcd`, `comb`, `isclose`, `fsum`, …), `_operator` | `stdlib/math.rs`, `math_integer.rs`, `operator/` | `CALLG` |
   | `_struct`, `binascii`, `zlib`, `_codecs`, `_hashlib` on small inputs | `stdlib/struct/`, `binascii.rs`, `zlib.rs`, `codecs.rs`, `hashlib/` | no trace |
   | `_heapq`, `_bisect` (`key=`) | `stdlib/heapq.rs`, `bisect.rs` | `CALLG` |
   | `_collections`, `_functools`, `_queue` | `stdlib/collections/`, `functools/`, `queue.rs` | mixed |
   | `_io` writers and readers (P5) | `stdlib/io/` | no trace except `StringIO` |
   | `_sre` (`sub`, `split`, `findall`, `finditer`, `fullmatch`) | `stdlib/sre.rs` | no trace except `match` |
   | `_json`, `_pickle`, `_csv` | `stdlib/json/`, `pickle/`, `csv.rs` | no trace |
   | `_abc`, `_weakref`, `_thread`, `_random` | `stdlib/abc.rs`, `weakref/`, `thread.rs`, `random.rs` | mixed |

   - A native that blocks or releases the GIL (`os.stat`, `socket.send`, `time.sleep`) keeps
     the generic step and says so.
   - Accept: of the 136 kernels, none ends in `mostly fallback` because of a native, and none
     is slower than CPython.
   - JavaScript: the retrofit table of `docs/roadmap/bun-compat.md` ("JIT-visible natives").
   - Status (awaiting build): leaf declarations take argument kinds
     (`MethodDef::as_leaf_when`, `objects::LeafArg`). Declared: `zlib.crc32`/`adler32`
     (exact `bytes` up to the 5 KiB GIL-release size, a start value in `u32_mask`'s quiet
     range), `binascii.hexlify`/`b2a_hex`/`b2a_base64` (exact `bytes`),
     `unhexlify`/`a2b_hex`/`a2b_base64` (exact `str` or `bytes`), `crc32`/`crc_hqx`;
     `_hashlib.openssl_*` constructors (`bytes` up to `_GIL_MINSIZE`), `HASH.update`,
     `digest`, `hexdigest`, `copy` (their lock may wait with the GIL released:
     `SigEffects::YIELDS`); `struct.pack`/`unpack`/`unpack_from`/`calcsize` and
     `Struct.pack`/`unpack`/`unpack_from` (an exact `str` or `bytes` format, `int`/`float`
     values, an exact `bytes` buffer, at most two arguments); `math`'s functions of one or
     two numbers and `math.integer`'s of one or two ints (immediate `int`s and `float`s);
     `operator`'s arithmetic, bitwise, comparison and truth functions on numbers, its
     identity tests, `_compare_digest` on exact `str`/`bytes`; `posix._path_normpath`,
     `_path_splitroot_ex` and `fspath` on exact `str`/`bytes`; `str`'s and the shared
     `bytes`/`bytearray` methods (case conversions, predicates, searches, splits, strips,
     padding, `hex`) on exact `str`/`bytes` operands and immediate `int`s; tested by
     `crates/cli/tests/jit_leaf_families.rs`.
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
4. **IR for the smallest operations.** `bisect_left`/`bisect_right` on exact lists of floats
   or ints as IR instead of the `bisect_scalar` helper (6.2 → ≤ 3 ns; fasta −1.5 ms; unrolled
   branch-free probes measured slower than the helper in fasta's loop, 35 against 27 cycles
   an item, and a length-specialized version deoptimizes when the table's size changes);
   `deque.append`/`popleft` on the ring buffer (39 → ≤ 8 ns a pair); `lru_cache` hit with one
   hashable argument as a dict probe; `isinstance(x, ABC)` as a guard on `_abc`'s invalidation
   counter and the object's type (132 → ≤ 5 ns); `attrgetter`/`itemgetter`/`methodcaller`
   objects lowered to what they stand for (68 → ≤ 10 ns a pair); a `Struct` with a fixed-size
   format as stores and loads (100 → ≤ 30 ns for pack + unpack); float and int format specs
   in f-strings without a helper per field (386 → ≤ 200 ns for `f'{i} {x:>8.3f} {s!r}'`).
5. **Bodies slower than CPython's C** (no JIT files; one commit each, with its micro row):
   `posix._path_normpath` (197 → ≤ 50 ns), `binascii.hexlify` (98 → ≤ 20 ns), `zlib.crc32` on
   short input (68 → ≤ 20 ns), `codecs.encode`/`decode` by codec name (189 → ≤ 60 ns),
   `SimpleQueue` (59 → ≤ 20 ns), `math.comb`/`isclose`, `weakref.ref()` call,
   `_count_elements`, small `pickle.loads` (596 → ≤ 400 ns) and dict-heavy unpickling
   (216 → ≤ 166 µs for 1,000 string keys), `BytesIO.write` (22 → ≤ 12 ns), `Decimal` through
   `crates/capi` (5.2×: cheaper C objects first, a Rust `_decimal` only if that fails).

## P5 — Text and binary output and input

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
   - Same files as item 1; after it. Effort S; risk low. PLB does not run this way.
3. **Text and buffered files in traces.**
   - Design: trace bodies for `TextIOWrapper.write`, `readline`, `__next__` and
     `BufferedWriter.write`, `BufferedReader.readline`/`read` on the exact-`FileIO` fast paths
     that `buffered.rs` and `text/wrapper.rs` already have, as `StringIO` has them.
   - Accept: `f.write(short)` ≤ 12 ns (34.8 ns; `StringIO` 17 ns), `for line in f` ≤ 30 ns per
     line (57.8 ns), `bw.write(60 bytes)` ≤ 15 ns (27 ns).
   - Tests: `test_io`, `corpus/t6/io_open`, `corpus/t6/byte_throughput`, the micros of
     `docs/io-perf.md`.
   - Same files as item 1; after it. Effort M; risk medium (the lock, `closed` and detach
     states must fail the guard).
4. **`open` to `close`.** 16 µs against CPython's 12 µs for `open`, `read(64)`, `close`.
   Files: `crates/builtins/src/stdlib/io/open.rs`, `file.rs`. Accept: ≤ 10 µs. Effort S.
5. **JavaScript.**
   - `console.log` keeps one `write(2)` per call; joining the writes of one event-loop turn
     was considered and declined. The call itself gets cheaper: a format string or several
     arguments are formatted natively into one buffer (`lib/ts/node/console.ts`,
     `lib/ts/internal/fd-stream.ts`): ≤ bun's 0.59 µs (1.37 µs).
   - `node:fs` as Rust classes and functions in the ADR 0200 style: load ≤ 0.3 ms (5.1 ms),
     `existsSync`/`statSync`/`writeFileSync`/`readFileSync` ≤ bun on each row
     (`lib/ts/node/fs.ts`, `lib/ts/internal/fs`). The same for `path` (0.89 ms to load, 1.7×
     bun per call), `util` (`format`, `inspect`), `url` (`new URL` 6× bun: native parse with
     lazily materialized components), `crypto` hashes and `Buffer`/`TextEncoder`/
     `TextDecoder` on short inputs (3.7–5.5× bun).

## Module summary

| Module | Today | Measured | Target | Unit | Effort | Risk |
|---|---|---|---|---|---|---|
| `print`, `io` text and buffered writers | native; one-`str` fast path | 88 ns a line (0.5× CPython); 160 ns for two arguments | every common shape direct; in traces | P5 | S–M | low–medium |
| `site`, `os`, `posixpath`, `_collections_abc`, `abc` | Python, run at every start | 2.0 ms | Rust modules | 3.4, 3.5 | L, M | medium |
| `enum` | Python | 974 µs import; 15–17 µs a member | Rust | P1.4 | XL | high |
| `re` | Python compiler, native engine | 1.0 ms import; cold compile 5.6×; first match up to 8 ms | native compiler, Rust module | P2.2, 3.3 | L | medium |
| `collections`, `functools`, `contextlib`, `weakref` | native cores under Python modules | 0.3 ms each; `namedtuple()` 21 µs | Rust modules | 3.2, 3.21 | L | medium |
| `http`, `socketserver` | Python with `_x2_http` leaves | 1.3 ms import; 18 µs a request | Rust classes | 3.9, 3.10 | L | medium–high |
| `email` | Python, one owned module | 1.9 ms import | Rust classes | 3.6, 3.7 | L | medium–high |
| `urllib` | Python, one owned module | 1.1 ms import; 12 µs a request | Rust classes | 3.8, 3.12 | M, L | medium |
| `socket`, `selectors` | Python over natives | 1.5 ms import; 16 µs a connection | Rust classes | 3.13 | L | medium |
| `threading`, `queue`, `concurrent.futures` | Python over `_thread` | 0.8 ms import; `Event`/`Condition` 1.4× | Rust classes, native wait queue | 3.14, 3.15 | L, M | high, medium |
| `multiprocessing` | Python, three owned modules | 13 ms to a `Pool`; round trip 3–4× CPython | Rust classes, GIL-free loops | 3.16, 3.17 | L, XL | high |
| `logging` | Python | 1.0 ms import; 2.8 µs a record | Rust classes | 3.18 | L | high |
| `asyncio` | native futures and tasks, Python loop | 25.8 ms import with dependencies; 1.2–1.35× | Rust loop, precompiled coroutines | 3.19 | XL | high |
| `json`, `codecs` | owned Python over `_json`; Python | 0.7 ms, 1.0 ms import | Rust modules | 3.22, 3.23 | M | low, medium |
| `datetime` | Python compiled as builtin | 3.3 ms import; 9–77× | native types | 3.24 | XL | high |
| `html`, `textwrap`, `tempfile` | Python | 3.5 ms, 1.3 ms, 0.2 ms (+2.2 ms of imports) | Rust modules | 3.1, 3.20, 3.11 | S, S, M | low–medium |
| `pickle`, `struct`, `binascii`, `zlib`, `bisect`, `heapq`, `itertools` | native | 0.2–4.3× CPython | bodies, declarations, IR | P4 | S each | low |
| `decimal` | C through `capi` | 5.2× | cheaper C objects | P4.5 | M | medium |

## Order

| Milestone | Units | Done when |
|---|---|---|
| M1 | P0; P1 items 1–3; P2 items 1–3; P5 items 1 and 4; 3.24's first commits | the kit's test port passes; fasta ≤ 34 ms; 23 cold regex compiles ≤ 0.3 ms |
| M2 | P1 item 4; 3.1, 3.3–3.12, 3.20 | http-server set imports ≤ 12 ms; an empty script starts within 0.6 ms of `-S`; http-server ≤ 120 ms |
| M3 | 3.2, 3.13–3.19 (after T5 and T6) | `pool16.py` ≤ 30 ms; coro-prime-sieve ≤ 20 ms; knucleotide ≤ 65 ms |
| M4 | P4 (after T3–T5); P5 items 2, 3 and 5; 3.21–3.23 | no library kernel slower than CPython |
| M5 | 3.25, the rest of 3.24 | the union of PLB's import closures has no Python module; `datetime` at CPython's speed |

Units of P3 are independent unless they name a dependency; each lands with its gate tests
green under both `-X native_stdlib` settings.
