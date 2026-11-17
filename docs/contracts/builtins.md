# Native builtins and standard library integration

Covers PLAN.md §2.9: native builtins and standard library integration.

Crates that must obey this contract: `builtins`, `vm`, `objects`.

Supporting research: `reports/06-calls-control.md` §3–4; `reports/03-tables-dicts.md` §3–4; `reports/00-synthesis.md`. PLAN.md wins wherever research disagrees.

- Native functions receive `(th, args: *const Value, nargs, kwnames)` pointing into the caller's stack window and return a `Value` or `Value::ERR`.
- Dunder dispatch goes through per-type slot tables filled at class creation and refreshed on type mutation.
- Pure-Python stdlib modules are loaded from the pinned CPython 3.14 `Lib/` directory unchanged. Their C accelerators are reimplemented natively in `crates/builtins` as needed.

## `_x2`: x2-native introspection (ADR 0031)

`crates/builtins/src/stdlib/x2_introspect.rs`, registered as `_x2`:

| Function | Result |
|---|---|
| `dis(x, /, *, file=None, adaptive=False)` | Writes the `x2 --dump=bc` listing of `x` to `file.write` (`sys.stdout` when `None`). `x`: code object, function, bound method (`__func__`), generator/coroutine/async generator (`gi_code`/`cr_code`/`ag_code`), class or module (every `__dict__` member with code, sorted by name, each under `Disassembly of NAME:` and followed by a blank line). Nested code objects follow depth-first. `adaptive=True` appends `  \| EXEC_OPNAME specialised\|disabled\|warming N misses=N respecs=N` to each site-bearing instruction. Anything else: `TypeError: don't know how to disassemble T objects`. |
| `code_info(code)` | dict: `name`, `qualname`, `argcount`, `posonlyargcount`, `kwonlyargcount`, `nlocals`, `framesize`, `flags`, `words`, `slots` (tuple of slot names), `constants` (tuple of their `--dump=bc` texts), `names`, `loops` (tuple of PCs), `exceptions` (list of `(start, end, target, exc_dst)`), `live_tops` (tuple, one per code word). |
| `live_sets(code)` | `{'rows': {pc: (reg, ...)}, 'loops': {pc: (reg, ...)}}`, registers live on entry (codegen.md §1.3.2). |
| `cache_stats()` | `{'enabled': False}`, or under `--cache-stats` also one dict per site kind (`attr`, `global`, `call`, `item`, `iter`) with `specialised`, `failed`, `hits`, `misses`, `despecialised`, `disabled`. |
| `gc_stats()` | the collector's counters: `collections`, `minor`, `major`, `slices`, `promoted`, `objects_allocated`, `bytes_allocated`, `objects_collected`, `bytes_collected`, `live_objects`, `live_bytes`, `peak_committed_bytes`, `max_pause_us`, `total_pause_us`, `pause_histogram` (list). |

`code_info` and `live_sets` accept anything `dis` resolves to one code object (`TypeError:
NAME() expected a code object or a function, not 'T'` otherwise).

## `_socket` and `select` (ADR 0032)

`crates/builtins/src/stdlib/socket.rs` (+ `socket/{address,constants,message,object,resolver}.rs`),
registered as `_socket`; `crates/builtins/src/stdlib/select.rs` (+ `select/{poll,kqueue,epoll}.rs`),
registered as `select`. They serve CPython's unchanged `socket.py`, `selectors.py`,
`socketserver`, `asyncio` and `logging.handlers`.

- `_socket.socket` (`TypeKey` `_socket.socket`) is a subclassable native type holding the
  descriptor, family, type (Linux: without `SOCK_NONBLOCK`/`SOCK_CLOEXEC`), protocol and a
  timeout in nanoseconds (`-1` blocking, `0` non-blocking, positive: wait with `poll(2)` before
  each attempt). New descriptors are close-on-exec. `__del__` emits
  `ResourceWarning: unclosed <repr>` with the socket as source, then closes; payload `Drop`
  closes a descriptor no finalizer closed.
- Every blocking call retries `EINTR` after `VmThread::service_poll` (signal handlers may
  raise), recomputing the remaining timeout; timeouts raise `TimeoutError('timed out')`,
  `connect_ex` returns `EWOULDBLOCK` instead. Errors are errno-mapped `OSError` subclasses;
  resolver failures raise `socket.gaierror(code, gai_strerror)` / `socket.herror`.
- Audit events: `socket.__new__`, `socket.bind`, `socket.connect` (also `connect_ex`),
  `socket.sendto`, `socket.sendmsg`, `socket.getaddrinfo`, `socket.gethostbyname` (also
  `gethostbyname_ex`), `socket.gethostbyaddr`, `socket.gethostname`, `socket.sethostname`,
  `socket.getnameinfo`, `socket.getservbyname`, `socket.getservbyport`.
- `select.select` uses `select(2)` (`FD_SETSIZE` limit); `select.poll()` objects keep
  registrations in insertion order; `kqueue`/`kevent` exist on macOS, `epoll` on Linux.
  `select.error is OSError`.
- Buffers are acquired per attempt and scatter/gather data is copied (ADR 0032).

## `binascii`, `zlib`, `array` (native, safe Rust)

- `stdlib/clinic.rs` binds mixed positional-only / keyword / keyword-only signatures with
  Argument Clinic's messages (`Signature` + `clinic::bind`), plus the `bool`, `int`,
  `Py_ssize_t` and bitwise `unsigned int` (`I`) converters; new native modules use it.
- `binascii` (`stdlib/binascii.rs`): every 3.15 function with CPython's acceptance rules
  (strict and lenient base64, base32, Ascii85/base85/Z85, uuencode, quoted-printable, hex
  with `sep`/`bytes_per_sep`),
  `crc32` (shared with `zlib`) and `crc_hqx`; `Error` (`ValueError`) and `Incomplete`
  (`Exception`) are heap classes with `__module__ == 'binascii'`. `a2b_*` accept ASCII `str`.
- `zlib` (`stdlib/zlib.rs`, `zlib/inflate.rs`, `zlib/deflate.rs`): exact, resumable inflate
  for raw/zlib/gzip/auto `wbits` with zlib's messages; deflate with real compression whose
  bytes may differ from zlib's (ADR 0034); `Compress`/`Decompress` (`copy`, `__copy__`,
  `__deepcopy__`, `unused_data`, `unconsumed_tail`, `eof`), `_ZlibDecompressor`, constants,
  `ZLIB_VERSION == ZLIB_RUNTIME_VERSION == '1.3.1'`.
- `array` (`stdlib/array.rs`): `array.array` (base type, subclassable) over native-endian
  storage shared through `Rc`; buffer export (`u` exports format `w`) pins the storage with an
  `ExportCounter`, and every resizing operation raises `BufferError: cannot resize an array
  that is exporting buffers` while a view is live. Pickling uses `_array_reconstructor` with
  CPython's machine format codes from protocol 3.

## `_posixsubprocess`, `pwd`, `grp`, `resource`, `fcntl`, `termios`

`crates/builtins/src/stdlib/{posixsubprocess,pwd,grp,resource,fcntl,termios}.rs`, each registered
under its CPython name. Positional-only signatures bind through `stdlib/clinic.rs`; descriptors
convert like `PyObject_AsFileDescriptor` (`fcntl::file_descriptor`, shared with `termios`);
uids and gids like `_Py_Uid_Converter`/`_Py_Gid_Converter`
(`posixsubprocess::id_converter`/`id_value`, shared with `pwd`/`grp`).

- `_posixsubprocess.fork_exec` takes CPython 3.14's 22 positional arguments and checks them in
  CPython's order. Everything the child needs (argv, executable list, environment, cwd, kept
  descriptors, groups) is converted before `fork`; without `preexec_fn` the child makes only
  async-signal-safe calls on that data. With `preexec_fn`, the `os.register_at_fork` callbacks run
  around the fork (`before`, `after_in_child`, `after_in_parent`), and the child calls the
  function before closing descriptors. Failures reach the parent through `errpipe_write` as
  `OSError:<hex errno>:` plus `noexec` before `preexec_fn`, `noexec:chdir` for the working
  directory, or `SubprocessError:0:Exception occurred in preexec_fn.`; the child then
  `_exit(255)`s. `close_fds` uses `close_range` between the kept descriptors on Linux and
  `proc_pidinfo(PROC_PIDLISTFDS)` into a stack buffer on macOS; otherwise every number below
  `_SC_OPEN_MAX` is closed.
- `pwd`/`grp` use the reentrant `get*_r` calls (the buffer doubles on `ERANGE`) and
  `get*ent` for `getpwall`/`getgrall`; strings decode with the filesystem encoding. The struct
  sequences are `pwd.struct_passwd`, `grp.struct_group`, `resource.struct_rusage` (registered
  `TypeKey`s).
- `resource` reports limits as signed `long long`s, so glibc's `RLIM_INFINITY` is `-1`. Limit
  arguments are any int up to `rlim_t`, or the negative value equal to `RLIM_INFINITY`.
  `EINVAL`/`EPERM` from `setrlimit`/`prlimit` (Linux only) become CPython's `ValueError`s.
  Audit events: `resource.setrlimit`, `resource.prlimit`.
- `fcntl.fcntl`/`ioctl` copy `str`/bytes-like third arguments of up to 1024 bytes, with
  `fcntl`'s overrun guard. `ioctl` with a writable buffer and `mutate_flag` writes the result
  back, or passes buffers over 1024 bytes directly. Audit events: `fcntl.fcntl`, `fcntl.ioctl`,
  `fcntl.flock`, `fcntl.lockf`. `termios.error` is a heap `Exception` subclass raised as
  `(errno, strerror)`.
- Constant tables come from `libc`. macOS names `libc` lacks carry CPython 3.14.6's macOS values.
  On Linux the GNU extensions carry their glibc/uapi values; that Linux list has not been checked
  against a Linux CPython.

## `unicodedata`, `_json`, `_csv`, `cmath`, `_statistics`, `_queue`, `_pickle`, `_locale`, `_suggestions` (ADR 0035)

Files: `crates/builtins/src/stdlib/{unicodedata,json,csv,cmath,statistics,queue}.rs`
(`json/{scanner,encoder}.rs`), tests `crates/builtins/tests/stdlib_<module>.rs`.

- **`unicodedata`** reads only the `unicode` crate. Module functions and `UCD` methods share
  one method table; the receiver selects the database (`unicode::*` for the module,
  `unicode::ucd_3_2_0::*` for the `ucd_3_2_0` instance, the only `UCD` instance). `normalize`
  and `is_normalized` apply CPython's quick check (current database only) before
  `unicode::normalization::normalize`. `_ucnhash_CAPI` is not exported.
- **`unicode` crate additions**: `normalization::{Form, Version, QuickCheck, quick_check,
  normalize}`, `ucd_3_2_0::{category, bidirectional, east_asian_width, combining, mirrored,
  decomposition, decimal, digit, numeric, name}`, `lookup_canonical` (no aliases) and
  `Rational::to_f64`. Regenerate with `python3.14 crates/unicode/generate.py`; the crate tests
  hold oracle checksums for both views and all normalization forms.
- **`_json`** follows `Modules/_json.c` operation for operation. The encoder writes one
  code-point buffer and returns a one-item tuple; it escapes strings inline when `encoder`
  is one of this module's two escapers (CPython's `fast_encode`), otherwise calls it.
  Errors carry CPython's `when serializing …` notes; recursion is bounded by
  `Rt::check_native_stack`. `JSONDecodeError` is built by importing `json.decoder`.
- **`_csv`** keeps the dialect registry and field limit as per-interpreter `StateKey`
  state; `Dialect`, `reader`, `writer` and `Error` are registered once per interpreter.
  Reader parsing state is local to each `__next__` call; the field list lives in the reader.
- **`cmath`, `_statistics`**: libm through `unsafe extern "C"` `safe fn` declarations, and
  `f64::mul_add` exactly where clang's `-ffp-contract=on` fuses CPython's C expressions.
  `cmath` converts arguments with `objects::complex::as_c_complex` (`PyComplex_AsCComplex`).
- **`_queue`**: items in a list field consumed from a head index; timed `get` polls with
  `time::sleep_seconds`; an untimed blocking `get` on an empty queue raises `RuntimeError`.
- **`_pickle`** (`stdlib/pickle.rs`, `pickle/{pickler,unpickler}.rs`): a port of
  `Modules/_pickle.c` producing byte-identical output. `Pickler`/`Unpickler` payloads keep
  the memo, object stack and marks in `RefCell`s that are traced and never borrowed across a
  call into Python; output is built in a Rust `Vec<u8>` with CPython's framing and flushed to
  `file.write` once per `dump`. The module state captures `copyreg`'s dispatch table and
  extension registries, `_compat_pickle`'s mappings, `codecs.encode` and `functools.partial`
  at import, as CPython's module state does. Exact `Pickler`/`Unpickler` instances emulate
  the C types' `persistent_id`/`persistent_load` slots with getsets over instance fields.
- **`_locale`** (`stdlib/locale.rs`): `setlocale`, `localeconv`, `nl_langinfo`, `strcoll`,
  `strxfrm` and `getencoding` over the C library (`libc` plus `wcscoll`/`wcsxfrm`/`mbrtowc`
  declarations). `init` performs CPython's startup `setlocale(LC_CTYPE, "")`, so
  `locale.getlocale()` reports the environment's locale. C strings decode like
  `PyUnicode_DecodeLocale` (strict `mbrtowc` under the current `LC_CTYPE`, switched to the
  queried category exactly where `_localemodule.c` switches it).
- **`_suggestions`** (`stdlib/suggestions.rs`): `_generate_suggestions` over
  `vm::call::suggestion`, the same metric the native error renderer uses. Keyword-typo hints
  in `traceback` also need `SyntaxError._metadata` from the compiler.

## `posix` completeness (audited against CPython 3.14.6 on macOS)

`set(dir(posix))` on macOS equals the oracle's. `time`, `_signal`, `errno` and `_stat` also
match by name. The audit's additions are in `stdlib/posix/{process,vectored,metadata,terminal,
paths,linux}.rs`, plus `statvfs_result`/`waitid_result` in `records.rs`.

- Signatures follow the clinic definitions. Positional-only functions bind through
  `stdlib/clinic.rs` (`pread expected 3 arguments, got 2`). Keyword-capable ones use `posix`'s
  binder, which, like `_PyArg_UnpackKeywords`, checks the total argument count before the
  positional count. The `W*` status macros take `status=`; `register_at_fork()` with no
  arguments raises `At least one argument is required.`. In `time`, the `METH_VARARGS` functions
  keep `PyArg_ParseTuple`/`PyArg_UnpackTuple` wording and unqualified
  `name() takes no keyword arguments`.
- Interrupted system calls are retried after `VmThread::service_poll` (PEP 475), so signal
  handlers run and may raise. `waitpid` does the same. `mkfifo`/`mknod` errors carry no filename;
  `chown`/`chflags`/`statvfs`/`pathconf` path errors do. `listdir(fd)` errors name the
  descriptor.
- `wait3`/`wait4` import `resource` and return its `struct_rusage`. `waitid` returns `None` when
  `WNOHANG` finds no state change.
- Vectored I/O (`readv`, `writev`, `preadv`, `pwritev`, `readinto`) copies each Python buffer
  into owned storage around a single system call, so no export is held while handlers run. The
  kernel still sees CPython's iovec list: an empty list fails with `EINVAL`.
- Device numbers use `_Py_Dev_Converter` (`-1` is `NODEV`) and are returned as unsigned
  64-bit values.
- `device_encoding(fd)` is `'UTF-8'` for a terminal (x2 assumes a UTF-8 locale), `None`
  otherwise. `_inputhook()` returns 0 and `_is_inputhook_installed()` is `False`: x2 installs
  no input hook.
- Fork: `os.fork`/`os.forkpty`, and `_posixsubprocess` when it has a `preexec_fn`, call
  `posix::after_fork_child` in the child before the `after_in_child` hooks. The interpreter has a
  single mutator, so the child is an exact copy of the running thread: heap, collector, frames
  and module state carry over unchanged. Only signals tripped in the parent are forgotten
  (`signal::after_fork_child`: the pending bits and the `POLL_SIGNAL` request), as CPython's
  `_PySignal_AfterFork` does. Dispositions, handlers and the wakeup descriptor are inherited.
  Python-level state (threading, random, logging) resets through `register_at_fork`. x2 does
  not emit CPython's `DeprecationWarning` for forking a multi-threaded process.
- Linux (`linux.rs`, from `libc` names, not checked against a Linux CPython):
  - `pipe2`, `eventfd`, `eventfd_read`, `eventfd_write`
  - `timerfd_create`, `timerfd_settime`, `timerfd_settime_ns`, `timerfd_gettime`,
    `timerfd_gettime_ns`
  - `memfd_create`, `splice`, `copy_file_range`, `fdatasync`, `posix_fallocate`,
    `posix_fadvise`
  - `getxattr`, `setxattr`, `listxattr`, `removexattr`
  - `sched_getaffinity`, `sched_setaffinity`, `pidfd_open`, `getrandom`, `unshare`, `setns`
  - `getresuid`, `getresgid`, `setresuid`, `setresgid`

## `pyexpat` (from scratch, expat 2.8.1 behaviour)

`crates/builtins/src/stdlib/pyexpat.rs` + `pyexpat/{engine,dtd,scan,text,errors,parser}.rs`.
A non-validating XML 1.0 (fifth edition name classes) + Namespaces parser. `engine::Core`
decodes input (UTF-8, UTF-16 by BOM/pattern, ISO-8859-1, US-ASCII natively; other declared
or forced encodings through a 256-entry table built with Python's codecs, as CPython's
unknown-encoding handler: multi-byte codecs raise `ValueError`), scans one token per step
and queues events carrying the expat event position; `parser.rs` dispatches them to the
Python handlers (read fresh before every event, so handlers may change handlers).
- Positions: lines/columns count characters (a BOM is column 0), byte indexes count input
  bytes; events from internal entities report the outermost reference.
- Character data is delivered up to the end of the available input, split at newlines and
  references, exactly as expat; `buffer_text` buffers UTF-8 bytes and flushes before other
  handlers and at the end of every `Parse`. Expat's reparse deferral is emulated (a call
  that consumed nothing is not retried until the unparsed input doubles).
- Unhandled markup goes to `DefaultHandler`/`DefaultHandlerExpand` token by token; a set
  `DefaultHandler` stops internal-entity expansion.
- Billion-laughs protection counts expanded entity text against the input bytes.
- `xml.etree.ElementTree` runs on the pure-Python `XMLParser`/`TreeBuilder` (no
  `_elementtree`): correct, but parsing allocates Python `Element` objects through Python
  code and is several times slower than CPython's C accelerator.

## `_hashlib` and `_hmac`

`crates/builtins/src/stdlib/hashlib.rs` (+ `hashlib/{digest,extra}.rs`) and `hmac.rs`.
Digests come from the shared engines in `hash/` plus RIPEMD-160, SM3 and SHA-512/224,
SHA-512/256 (`extra.rs`). Names resolve like OpenSSL: Python names exactly, then OpenSSL
aliases case-insensitively. PBKDF2 and scrypt (RFC 8018/7914) run natively; scrypt's
memory limit follows OpenSSL (`128·r·(N+p+2)` bytes against `maxmem`, default 32 MiB).

## Python 3.15: native modules m–z (ADR 0043)

- **Time conversions** (`stdlib/time.rs`: `Round`, `object_to_ns`, `object_to_time_t`,
  `object_to_fraction`): one port of 3.15's `Python/pytime.c` used by `time`, `select`,
  `_socket`, `_thread`, `_queue`, `signal` and `posix.utime`. `__index__` values convert as
  ints; anything else through `float()` (`__float__` objects are accepted); errors are
  `must be real number, not T`, `timestamp out of range for C PyTime_t` (durations) and
  `timestamp out of range for platform time_t` (timestamps). Select-family wrappers say
  `timeout must be a real number or None, not T`.
- **`clinic.rs`**: `u32_mask` (`I`) warns `DeprecationWarning("integer value out of range")`
  outside `[-2**31, 2**32-1]`; `ssize` overflows with `Python int too large to convert to C
  ssize_t`.
- **`math` / `_math_integer`** (`math.rs`, `math_integer.rs`): `fmax`, `fmin`, `isnormal`,
  `issubnormal`, `signbit`; the integer functions live in `_math_integer` (`__name__ ==
  'math.integer'`, spec name `_math_integer`), `math` copies the same function objects and
  publishes the module as `math.integer` and `sys.modules['math.integer']`.
- **`marshal`**: version 6, frozendict type code `'}'` (referenceable once complete, like
  slices).
  Code objects use type code `'C'` (ADR 0079): a kind byte, then the `compiler::cache` blob
  of `vm::code::to_unit(code)` (kind 0, verified when loaded) or the `types.CodeType` fields of
  a stand-in (kind 1, referenceable once rebuilt); CPython's `'c'` is refused.
- **`_pickle`**: global names are mangled (`A.__B` → `A._A__B`) before lookup and output.
- **`_sre`**: `Pattern.prefixmatch`/`Scanner.prefixmatch` (`match` is an alias whose
  argument errors name `prefixmatch`); locale-ignoring sets test both cases per member.
- **`_struct`**: `Zf`/`Zd`, non-ASCII formats raise `ValueError`, `__new__` compiles the
  format (subclass `__init__` arguments only warn), explicit re-`__init__` warns
  `FutureWarning`, `format`/`size` are members, clinic-style `pack`/`pack_into` errors.
- **`_warnings`**: 3.15 `_warnings.c` semantics (exact Warning type check, `not class 'X'`,
  no filename-derived module, `module=`/source line passed to `WarningMessage`,
  frozendict `module_globals`).
- **`mmap`** (`flush(offset, size=-1, /, *, flags)`, `MS_*`, `set_name`, `size()` of
  anonymous/untracked maps, conversions before bounds checks), **`zlib`**
  (`adler32_combine`, `crc32_combine`, deprecated `__version__` via module `__getattr__`),
  **`resource`** (unsigned limits, `RLIM_SAVED_*`), **`posix`** (`NODEV`, METH_O
  `_path_splitroot_ex`, `count cannot be negative`), **`pyexpat`** (2.9.0, no reentrant
  `Parse`/`ParseFile`, handler-return notes), **`_opcode`** (3.15 tables, no
  `ENABLE_SPECIALIZATION_FT`), **`_queue`** (`SimpleQueue.__sizeof__`), **`_thread`**
  (`lock()`/`RLock()` reject arguments), **`_random`** (immutable `Random`), **`_socket`**
  (3.15 `setsockopt` checks).

## Python 3.15: native modules a–l (ADR 0046)

Changes measured against CPython 3.15.2 (`Modules/*.c` of the v3.15.2 tag); the comparison
tool is `corpus/tools/native_diff.py` (`dump` under any interpreter, `diff`, `compare`).

- **`binascii`**: `a2b_base32`/`b2a_base32`, `a2b_ascii85`/`b2a_ascii85` (`foldspaces`,
  `adobe`, `pad`, `wrapcol`), `a2b_base85`/`b2a_base85` (custom alphabets: Z85), the ten
  `*_ALPHABET` constants, and the new keywords: `a2b_base64(strict_mode, padded, alphabet,
  ignorechars, canonical)` (strict by default exactly when `ignorechars` is given),
  `b2a_base64(padded, wrapcol, newline, alphabet)`, `a2b_hex`/`unhexlify(ignorechars)`.
  Decoders follow 3.15's state machines and messages (`Excess data after padding`,
  `Non-zero padding bits`, `Odd number of hexadecimal digits`, ...); `wrapcol` rounds to
  whole groups (4, 8 or 5 characters; Ascii85 wraps exactly and keeps `~>` together);
  `size_t` arguments refuse negatives; `bytes_per_sep` is a `Py_ssize_t`; `sep` follows
  `_Py_strhex_impl` (`sep must be str or bytes.`).
- **`array`**: typecodes `e` (binary16, `PyFloat_Pack2`/`Unpack2`, `float too large to pack
  with e format`), `Zf`/`Zd` (complex of two floats/doubles); `typecodes` is a tuple;
  machine format codes 22–27; non-`str` typecodes raise `array() argument 1 must be str`.
  As in CPython, `append`/`insert`/`extend` of a too-large `e` value grow the array before
  raising.
- **`_json`**: `make_scanner` reads `array_hook` (after `object_pairs_hook`); the encoder
  treats `frozendict` (and subclasses) as mappings; clinic-style `scanstring` and
  `encode_basestring*` messages; a `\uXXXX` escape may end the input.
- **`_codecs`**: `_normalize_encoding`; the registry key keeps everything but lowers ASCII
  letters and turns spaces into hyphens (`normalizestring`).
- **`_collections`**: native `OrderedDict` (`odict_keys`/`odict_values`/`odict_items`
  views, `odict_iterator`); `defaultdict | frozendict`.
- **`gc`**: `get_stats()` entries and callback info carry `candidates` and `duration`.
- **`faulthandler`**: keyword-only `max_threads` on `dump_traceback`, `enable`,
  `dump_traceback_later` and `register`; clinic conversions (`repeat`/`exit` are bools,
  `signum` a C `int`); 3.15 timeout conversion; thread names in dump headers.
- **`_hashlib`/`_hmac`/`_blake2`/shared engines (`hash.rs`)**: `unsupported hash algorithm
  NAME` messages (OpenSSL-prefixed after a failed fetch), XOF refusals for HMAC, the
  `string=` keyword warns `DeprecationWarning`, XOF lengths are `Py_ssize_t`
  (`length cannot be negative`, `digest length is too large`), BLAKE2 3.15 parameter
  messages and check order, scrypt messages.
- **`_io`**: `FileIO.mode` is `wb+` for `w+`, `readall()` refuses arguments, uninitialised
  `TextIOWrapper.closed` is `True`, `buffer` is a getset raising when detached,
  `StringIO.truncate(pos)` converts like `PyLong_AsLong`, the default text encoding is
  `utf-8` in UTF-8 mode and `nl_langinfo(CODESET)` (`_locale.locale_encoding`) otherwise;
  standard streams use `surrogateescape` in UTF-8 mode.
- **`_locale`**: `getencoding()` ignores UTF-8 mode; `setlocale(category, locale=None, /)`.
- **`_bisect`**, **`itertools`**: `lo`/`n`/`r cannot be negative`, checked while binding.
- **`_abc`**: an instance without `__class__` checks its type. **`_csv`**: dialect
  attribute errors other than `AttributeError` propagate. **`fcntl`**: buffer arguments
  over 1024 bytes are passed through a heap copy (no length error).

## `_bz2` and `_lzma` (ADR 0049)

`stdlib/bz2.rs` and `stdlib/lzma.rs` port CPython 3.15.2's `_bz2module.c`/`_lzmamodule.c`
over the system libbzip2 (1.0.8) and liblzma (xz 5.x) through hand-written declarations.
`BZ2Compressor(compresslevel=9, /)`, `BZ2Decompressor()`, `LZMACompressor(format, check,
preset, filters)`, `LZMADecompressor(format, memlimit, filters)`, `is_check_supported`,
`_encode_filter_properties`, `_decode_filter_properties`, `LZMAError` and every
`FORMAT_*`/`CHECK_*`/`FILTER_*`/`MF_*`/`MODE_*`/`PRESET_*` constant match CPython, including
messages, `max_length`/`needs_input`/`eof`/`unused_data`/`check` semantics and filter
specifier parsing. bzip2 output is byte-identical to CPython's; xz output is whatever the
system liblzma produces. `bz2.Output` is the shared `_BlocksOutputBuffer` equivalent.
