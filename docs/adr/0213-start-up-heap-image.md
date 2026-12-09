# 0213 — A heap image restores the start-up state instead of rebuilding it

## Context

Every x2 process builds the same objects before it runs a line of the user's program. PLB
runs each program as a fresh process with `--jit=on --baseline=on`, so this work is part of
every measured time. The start-up analysis (`local://startup.md`, HEAD `bd765cbe41`, Apple M4
Max, best of 60, `posix_spawn` harness) splits it as follows. Times are wall-clock ms.

| phase | empty.py | empty.js |
|---|---|---|
| `Interpreter::new`: `Rt::bootstrap` (`typeops::init` → `ready_static`, `intern_static`, `descr::from_method_def`), `RtShared::new`/`Heap::new`, `traceback::init` | 0.53 | 0.52 |
| `program::configure` + `builtins::install_with_options` (`sys::install`, module types, `refresh_builtin_module_names`) | 0.45 | 0.44 |
| `builtins::io::install` (standard streams 0.15, `setlocale` 0.13, stream types 0.07) + `jit::install` | 0.39 | 0.36 |
| `site` and its modules (`os`, `stat`, `posixpath`, `genericpath`, `_collections_abc`, `abc`, `_sitebuiltins`): bodies ≈1.1, code load ≈0.4, `FileFinder` listings ≈0.27 | 1.77 | 1.76 |
| JS context: `install_language` (includes one 0.45 ms minor GC) | – | 0.77 |
| `internal:bootstrap/node` → `node:process`, `node:buffer`, `node:events`, `py:time` (`tzset`), `internal:icu`, … | – | 1.45 |
| **rebuilt state, total** | **3.14** | **5.30** |
| whole process | 6.5–7.0 | 9.14 |

JS workers pay the same cost again. A `node:worker_threads` worker is a subinterpreter
(ADR 0194). `lib/ts/node/worker_threads.ts` creates it through `_interpreters.create()`, which
runs `Interpreter::new`, `builtins::install_with_options` and `program::start_subinterpreter`
(`site` unless `-S`). Then `_x2.run_js_worker` → `js_runtime::ensure_installed` installs the JS
language and runs `internal:bootstrap/node`. From `new Worker` to the first message takes 5.4–8.1 ms
per worker on HEAD (loaded machine, `/tmp/hs/wn.js 1`). `/tmp/plb/wk.js` (16 workers, 40
`postMessage` rounds) takes 39.4 ms in x2 against 33.8 ms in Bun (Main's measurement).

This ADR designs a heap image (snapshot) of the rebuilt state. Its constraints come from the
code as it is:

- **Heap** (`crates/gc`, docs/contracts/gc.md). The heap is non-moving and generational in
  place. Objects of up to 8192 bytes live in 256 KiB size-class chunks (`arena.rs`, `ARENA_SHIFT
  = 18`), carved from one reservation below `2**47`. Each chunk has side allocation, mark, age,
  release and freeze bitmaps, and its descriptor is a `Box<Arena>` in `Arenas::table`, indexed by
  chunk number. Larger objects live in 2 MiB pool chunks or in their own mappings (`large.rs`).
  Out-of-line buffers (list items, dict tables, string units) are heap objects of kind
  `ObjKind::Buffer` (`Heap::alloc_buffer`); the crate doc that says otherwise is stale.
  - The header (`abi::GcHeader`, 16 bytes) holds the type pointer, the `gc` byte (`OLD`,
    `WATCH`, `REMEMBERED`, `FINALIZED`), `kind`, `layout` and `aux`.
  - `Mapping::map_low` places reservations by hint. It starts at `0x1000_0000_0000`, so the first
    heap of a process lands at the same address on every run: `id()` values are already
    deterministic, and a fixed image base gives up no address randomization that exists today.
- **Values** (docs/contracts/value.md). A heap reference is `tag | address` with 47 address
  bits (rule V7). Adding a constant to the word moves the address without touching the tag, as
  long as the result stays below `2**47`. Raw object pointers (`Gc<T>`, `Cell<Option<Gc<Type>>>`)
  move the same way.
- **Pointers into the executable.** These are rebased by ASLR on every exec, and both PIE
  targets use ASLR:
  - native functions and descriptors hold `&'static MethodDef` (`descr.rs`, `Cell<Option<&'static
    MethodDef>>`);
  - `Type` holds `buffer: &'static BufferOps`, `iternext`, `iternext_into`, `iternext_fast`,
    `lock_enter` and `census_fields` (`fn` pointers);
  - `Native` payload objects start with `operations: *const Operations` (`native.rs`);
  - `MethodDef` itself holds `&'static str`.
- **Memory outside the heap.** Only kinds with a release function own memory outside the heap
  (`KindOps::release`, `HeapObject::OWNS_EXTERNAL`), and only four kinds have one:
  - `Code` (`vm/src/code.rs`): `block`, `sites`, `words`, `analyses`, the `pending` `Arc` to a
    `BlobImage` or compiled tree, and the JIT entry slots;
  - `ByteArray` (`base`);
  - `BigInt` (a wide `Integer`);
  - `Native` (an arbitrary inline Rust `T`, which may own `Vec`, `Box`, `Arc`, libuv handles or
    file descriptors). 52 payload types implement `NativeObject`.

  Every other kind can only reference heap objects, immediates and static data.
- **State outside the heap.** Rust-side tables that hold `Value`s are reported by
  `VmRoots::report` (`vm/src/state.rs`):
  - `RtShared::report_roots`: builtin types, `names`, the intern table, singletons, the weak
    table, method cache, literal shapes and C API roots;
  - the threads;
  - the `Interpreter` fields `builtins`, `modules`, `sys_module`, `types`, `superseded_types`,
    `states`, `intrinsics` and `common`;
  - the JIT engine.

  `StateKey`/`TypeKey` slots (`vm/src/registry.rs`) are process-wide counters, assigned in order
  of first use. The start-up code also writes process state outside any table: hooks (`Hooks`,
  `set_*_hook`), kind registrations, `sigaction` (`signal::install`), `setlocale` (`io::install`),
  `tzset` (`py:time`), libuv's loop, and `pthread_atfork`.
- **Hashing.** `str`/`bytes` hashes are `SipHash-1-3` under `RtShared::hash_key`. The key is
  random per process, or derived from `PYTHONHASHSEED` with CPython's LCG (`runtime.rs`
  `hash_secret`), so x2 reproduces CPython's hash values for a fixed seed. `Str::hash` caches the
  hash (`-1` until computed). Dict entries store hashes (`Entry { hash, key, value }`), as do set
  tables. `Type::shared_key_bloom` holds bits of string hashes. `object.__hash__` and
  `weakref.__hash__` derive from addresses.
- **Code cache** (ADR 0033, 0079, 0195). Start-up modules already load from blobs embedded in
  the executable (`source::startup_image`, `build_startup_modules`), and a module is used only
  when its source compares equal byte for byte. `X2_CODE_CACHE=0` costs +43 M instructions, so
  bytecode is not what is left: building the objects is.
- **Subinterpreters** (docs/design/subinterpreters.md, ADR 0089). Each interpreter has its own
  heap, builtin type objects, intern table and GIL. No object is shared between heaps, and
  several interpreters can start in parallel on different threads.

Measured on `/tmp/x2-head/x2` (`--heap-prof-md`, which takes a live-heap snapshot at exit, after the
exit collection; the scripts are empty, so the exit state is the start-up state):

| profile | live objects | heap bytes | `str` | `type` | GC buffers | `code` | `dict` | `set`+`frozenset` | edges | roots |
|---|---|---|---|---|---|---|---|---|---|---|
| `x2 -S empty.py` | 5,310 | 680,544 | | | | | | | 21,461 | 1,691 |
| `x2 empty.py` | 10,019 | 1,325,296 | 4,166 (311 KB) | 226 (289 KB) | 481 (239 KB) | 276 (88 KB) | 398 | 135 | 41,809 | 2,297 |
| `x2 -S empty.js` (≈ the JS image once `site` leaves the JS path) | 13,795 | 1,731,776 | 5,282 | 316 | 755 (295 KB) | 477 | 720 | 2 | 54,141 | 3,138 |
| `x2 empty.js` | 17,123 | 2,249,072 | 6,677 (466 KB) | 336 (430 KB) | 981 (405 KB) | 753 (241 KB) | 871 | 135 | 70,658 | 3,370 |

In `empty.py`, the native function and descriptor objects (each holding a pointer into the
executable) number 2,668: 861 `wrapper_descriptor`, 678 `method_descriptor`, 510
`builtin_function_or_method`, 370 `getset_descriptor`, 199 `member_descriptor` and 50
`classmethod_descriptor`. In `empty.js` they number 3,669.

Hashed containers (`/tmp/hs/rh.py`, py) hold 6,946 dict entries and 1,320 set entries, keyed by
1,871 distinct strings of 66,480 key bytes in total. The JS figure is about 2.2× that.

Code objects own about 300 KB outside the heap in py (`/tmp/hs/ext.py`: 376 code objects) and an
estimated 0.6–0.8 MB in js.

An image is therefore about **1.7 MB for py and 3 MB for js**.

## Decision

### 1. What the image is

A **heap image** is a file that holds:

- the live heap of an interpreter at a fixed point of start-up (the *capture point*);
- the Rust-side tables that hold its values;
- the logs needed to make it this process's state again.

A process whose image is valid creates its interpreter by mapping the image. It does not run
`Rt::bootstrap`, the builtin installers, `site` or the JS context. Then it runs, in recorded
order:

- **effects**: process-level side effects the skipped code would have made;
- **refresh hooks**: overwrite every environment-derived value in place.

The **cold path stays exactly as it is today.** It is the fallback for a missing, stale or
unusable image, and the reference the image is validated against. No installer changes order or
behaviour for the image's sake.

### 2. Profiles and capture points

An image belongs to one **profile**. A profile is a fixed start-up sequence with a capture
point after it:

| profile | used by | captured after |
|---|---|---|
| `py` | `x2 FILE.py`, `-c`, `-m`, stdin, REPL | `program::startup` up to and including `import site` (with `site.main()`), before `sys.path[0]` |
| `py-nosite` | the same with `-S` | the same, without `site` |
| `js` | `x2 FILE.{js,mjs,cjs,ts,tsx,…}` | `ensure_installed` (`install_language` + `internal:bootstrap/node`). `site` is included or left pending as the JS entry path does it: once the lazy-`site` change for JS entry points lands, the profile follows it |
| `sub` | `_interpreters.create`, `concurrent.interpreters`, `InterpreterPoolExecutor` | `program::start_subinterpreter` up to its `site` import, before `sys.path[0]` and `new_main` |
| `sub-js` | `node:worker_threads` workers | `sub` + `ensure_installed` |

The capture point is always at the top of `run_program` or of `interpreters::create`'s `init`.
No native frame holds values there, the value stack is empty, and no Python or JS frame is live.
Everything after it is unchanged: `sys.path[0]`, `__main__`, the target. `x2 --version`, `--help`
and other early exits never look at an image.

### 3. When images are built, and where they live

Images are built **on first use and cached on disk per environment**, not at build time.

- **Why not `build.rs` or a post-build xtask step.** The captured state depends on the
  installation:
  - `sys.path`, `sys.prefix`, module `__file__`/`__spec__`/`__cached__` and `co_filename` under
    the stdlib prefix (HEAD's stdlib is a uv-managed CPython tree outside the x2 build);
  - the user site directory under `HOME`;
  - `site-packages` contents and `.pth` files.

  An embedded image would be stale for every installation but the build machine's. Embedding also
  breaks the ad-hoc code signature of arm64 macOS binaries when it is appended after linking.
- **File.** `<user cache root>/x2/heap/<build-id>/<profile>-<key digest>.img`.
  - The user cache root is `vm::source::user_cache_root`, the code cache's root.
  - The directory is mode 0700 and owned by the euid. Files are mode 0400, written to
    `<name>.tmp.<pid>` and renamed into place, never rewritten.
  - A restore checks with `fstat` that the file is owned by the euid and not writable by group or
    others, as the code cache trusts `__pycache__`.
- **Writer.** A cold run that finds no valid image spawns `x2 --heap-image=write <profile>`
  detached (`posix_spawn`, new session, stdio on `/dev/null`, `nice` 10), with the same
  environment and the same profile-relevant options, and continues without waiting. It does this
  only when the cache root is writable and `X2_HEAP_IMAGE` is not `0`.
  - The writer takes `<name>.lock` with `O_CREAT|O_EXCL` (a lock older than 60 s is broken),
    builds, validates (§12), writes and renames.
  - A refusal (§5, for example a `sitecustomize`) writes `<profile>-<key digest>.no` with the
    reason, so later runs do not spawn again until the key changes.
  - The writer never touches the running program: the capture happens in its own process.
- **Priming.** `x2 --heap-image=prime` writes the `py`, `py-nosite`, `js`, `sub` and `sub-js` images
  for the current environment and waits. Install scripts and CI can run it. `x2
  --heap-image=info` prints the key, the probe log and why an image was or was not used.
- **Housekeeping.** The writer removes `<build-id>` directories older than 7 days other than its
  own, and keeps the 4 newest key digests per profile.

### 4. Validity key

`key digest = SHA-256` over a key record. The record is stored in the image's `KEY` section, so
`--heap-image=info` can show it. It holds:

1. **Build identity:** the executable's `LC_UUID` (macOS, read from `_dyld_get_image_header(0)`)
   or GNU build-id (Linux, from `PT_NOTE` via `dl_iterate_phdr`; the code is in
   `cli/src/crash/images.rs`). Without one, `(dev, ino, size, mtime_ns)` of the executable. Also
   the image format version, `compiler::cache::magic()` and the profile.
2. **Options that change start-up state:** the encoded `program::Flags` (`encode_flags`), `-X`
   options, `-W` options, `-b`, `int_max_str_digits`, `cpu_count`, `--no-addons`,
   `--experimental-stream-iter`, recursion limit and stack sizes from `VmConfig`.
3. **Environment variables that change start-up state:** name and value of every `PYTHON*` and
   `X2_*` variable, sorted, minus those the refresh hooks handle (`PYTHONHASHSEED`,
   `PYTHONUNBUFFERED`, `PYTHONIOENCODING`, `PYTHONLEGACYWINDOWSSTDIO`, `X2_HEAP_IMAGE`). Also
   `HOME`, and whether `getuid() == geteuid() && getgid() == getegid()` (`site.ENABLE_USER_SITE`).
4. **Installation plan:** `program::locate`'s result (executable, base executable, venv prefix)
   and the prefix/stdlib directories.

Ten fixed digits of the digest name the file. The full digest is compared after opening it.

**Probe log.** File-system facts the capture depended on are not in the key: they are re-checked
on every restore. During the writer's run, the import system and `site` record every path they
probed through the VM's file-system entry points:

- the native importer's `stat`/`fs::metadata`, `file_finder_fill_cache` directory listings and
  source reads;
- `posix.stat`/`lstat`/`listdir`/`scandir`/`open` called from `site`, `os` and `importlib`
  frames;
- `program::locate`'s probes (`pyvenv.cfg`, `._pth`, `lib/x2/bootstrap-digest`).

Each entry is `(path, operation, expectation)`. The expectation is either "missing (errno)" or
`(file type, dev, ino, size, mtime_ns, ctime_ns)`. For a file whose contents were read (a `.pth`
or `pyvenv.cfg`), it also holds a SHA-256 of the contents. A directory's `mtime_ns` stands for its
listing.

A restore re-runs one `stat`/`lstat` per entry and treats any difference as stale. HEAD's `py`
profile would probe about 20 paths: 20 `stat`s take **12 µs** on this machine (`/tmp/hs/st`).

As in ADR 0195, an entry is recorded only if its `ctime` second had passed before the writer read
it. Otherwise the image is not published: no metadata-only shortcut for a file still within its
file system's timestamp tick.

This is the same staleness model as the code cache's stat-keyed entries. The embedded start-up
blobs' byte comparison still guards the bytecode on the cold path.

**No image is used** (cold path, and the writer refuses where it applies) when any of these hold:

- `-v`, `-X importtime`, `-X tracemalloc`, `-X faulthandler`/`PYTHONFAULTHANDLER`;
- `X2_CODE_CACHE=0`;
- `--gc-stress`, `--gc-at`;
- `--record` or step profiles;
- an audit hook installed before start-up (`has_audit_callbacks`);
- `X2_HEAP_IMAGE=0`;
- no user cache root;
- an unsupported target (Windows, emscripten, 32-bit).

These configurations make start-up observable. `--gc-verify` and `--gc-stats` are allowed:
the heap is verified right after a restore.

### 5. What the writer captures and what it refuses

The writer runs the **unchanged cold start-up** of the profile in a canonical environment, up to
the capture point. The canonical environment keeps the key inputs (§4) and replaces everything
else with **canaries**: unique random strings such as `x2canary-<128 random bits>-argv1`.

- `environ` keeps the key variables and adds three canary variables.
- `argv`/`orig_argv` are canaries.
- The cwd is a fresh `0700` temporary directory with a canary name.
- `TZ` and `LANG`/`LC_ALL` are canaries.
- stdin, stdout and stderr are `/dev/null`.

At the capture point the writer:

1. **Detaches process-bound objects** (§6): it stores `UNBOUND` into the slots registered for
   them (`sys.stdin`/`stdout`/`stderr`, `__stdin__`/…, `Interpreter::rooted_stdio`, the JS host
   and loop, `process` handles) and records one refresh hook per slot.
2. **Collects.** A full, stop-the-world major with precise roots only. The native stack is not
   scanned: no native frame holds values at the capture point. Start-up garbage is not imaged.
3. **Walks** the live graph from the roots in report order, breadth-first. Each object is
   classified by its kind's image operations (§7). Any refusal stops the write with the object's
   kind, type and a root path such as `sys.modules['os'].__dict__['environ']._data`.
4. **Runs the censuses.** Each one compares process state with a copy taken before start-up. A
   difference that is not covered by an entry of the effect log stops the write.
   - open file descriptors: only 0, 1, 2 and the writer's own are allowed;
   - threads: only the main thread;
   - `sigaction` of every signal;
   - `setlocale(LC_ALL, NULL)`;
   - `environ`;
   - cwd and umask;
   - `pthread_atfork` registrations made through `pal`.
5. **Scans for canaries.** Any `str` or `bytes` in the image containing a canary is an
   environment value that leaked into state no refresh hook overwrites. The write stops, naming
   the root path.
6. **Refuses user code.** Any user code that ran before the capture point makes the environment
   non-imageable: a `sitecustomize` or `usercustomize` module found, or a `.pth` line starting
   with `import`. The writer records the refusal (§3).
7. **Serializes** (§8), restores its own image into a second heap in-process by the relocating
   path, compares the two graphs (§12), and publishes only if they are identical.

### 6. Environment-dependent state: excluded, refreshed or replayed

| state | treatment |
|---|---|
| hash seed / `str` and `bytes` hashes | per process, never imaged: cached hashes are written as `-1`, and every hashed structure is rebuilt at restore (§10) |
| `sys.argv`, `sys.orig_argv` | refresh: the lists stay, their contents are replaced (`decode_os_argv` included) |
| `sys.executable`, `_base_executable`, `prefix`/`exec_prefix` (venv) | key (installation plan); `program::startup`'s assignments run as a refresh hook, unchanged |
| `sys.path[0]` | after the capture point (unchanged code) |
| `sys.flags`, `_xoptions`, `warnoptions`, `dont_write_bytecode`, `pycache_prefix` | key |
| `posix.environ` | refresh: the dict is cleared and refilled from `environ` in place |
| `os.environ` / `os.environb` | refresh: `_data` is replaced from the refreshed `posix.environ` exactly as `os._createenviron` builds it (same key and value encoding); the `_Environ` objects keep their identity. Registered by the `posix` module for the `os` module object it finds in `sys.modules` |
| private OS state of a subinterpreter (ADR 0207/0208) | refresh (`sub*`) |
| cwd | not imaged: no start-up value depends on it (the canary scan enforces this) |
| standard streams | process-bound: created by a refresh hook that runs `install_standard_streams` (isatty, buffering, encodings, `PYTHONUNBUFFERED`, `PYTHONIOENCODING`); stream *types* and codec caches are in the image |
| C locale (`setlocale(LC_CTYPE, "")`) | effect, replayed in order. Values derived from it (stream encodings) come from the stream refresh |
| time zone (`tzset`, `time.timezone`/`altzone`/`tzname`/`daylight`), when `py:time` is in the profile | effect `tzset` + refresh of the four attributes, computed as `time`'s `init` computes them |
| `signal` handlers (`SIGINT` → `default_int_handler`, `SIGPIPE`/`SIGXFSZ` ignored, the wakeup fd) | effect (main interpreter only, as now); `_signal._state` is imaged |
| pid, ppid, uid, `process.pid`, `process.ppid` | not cached by Python start-up; JS `process` fields that cache them are refreshed |
| JS `process.argv`, `argv0`, `execArgv`, `execPath`, `env`, `cwd` cache, `title`, `hrtime` and `performance.timeOrigin` bases, `Date` origin | refresh hooks registered by the modules that compute them |
| JS `Math.random` state, `crypto` seeds, any PRNG state | refresh: reseeded from the OS as the cold path seeds them |
| JS host, event loop (`internal:loop`, ADR 0202), async watches, `Process` handles | process-bound, created by refresh hooks |
| ICU default locale (`internal:icu`) | refresh from `LANG`/`LC_*` (canary-checked) |
| atexit and at-fork registrations | Python-level ones are heap state (imaged); native `pthread_atfork` registrations are effects |
| thread state | fresh `ThreadState` for the restoring thread; the captured main thread's per-thread `StateKey` table is restored into it; `_thread` values derived from `pthread_self` are refreshed |
| JIT state | never imaged (§7 `Code`, `Function`); `jit::install` runs after the restore as now; `HotState` starts fresh |
| remote-debugging listener (ADR 0122), crash handler, profiles, event loop init | outside the image; `run_program` runs them as now |
| C API (`capi`), N-API | the writer refuses any C API binding state; `publish_hash_secret` runs after the restore |
| `gc` counters (`gc.get_count`, `gc.get_stats`, `--gc-stats`) | restored from the values the writer recorded *before* its capture collection, so a restored run reports what a cold run reports |

**Effect log.** Natives that change process state record `(effect id, payload)` while running
in the writer. Outside the writer, recording is a no-op behind one predictable branch. The
effects are `sigaction`, `setlocale`, `tzset`, `pthread_atfork` (through `pal`), `uv` loop init and
the signal wakeup fd. The restore replays them in recorded order. The census (§5) makes an
unrecorded effect a write error, not a silent difference.

**Refresh hooks.** A refresh hook is a `fn(&mut VmThread, &[Value]) -> PyResult<()>`, registered
by name in a static table (`vm::image::REFRESH`, extended by `builtins` the way `stdlib::register`
registers modules). While running in the writer, a module records `(hook name, argument values)`
at the point where its cold code computed the environment value. The restore runs the recorded
list in order.

Hooks overwrite in place and are idempotent. The validator (§12) checks that refresh(state built
under environment A) equals the cold state built under environment B.

### 7. Per-kind image operations

`gc::KindOps` gains a required field `image: ImagePolicy`. Registration fails to compile without
it, so a new kind cannot forget it.

```rust
/// How objects of a kind enter a heap image (ADR 0213).
pub enum ImagePolicy {
    /// No memory outside the heap: the image holds the object's bytes; the writer finds its
    /// heap and static pointers (§9) and applies `canonicalize`.
    Plain(&'static PlainImageOps),
    /// Owns memory outside the heap: `external` moves it into the image's external segment.
    External(&'static ExternalImageOps),
    /// Never imaged; the writer stops with the root path.
    Refuse(&'static str),
}

pub struct PlainImageOps {
    /// Puts run-dependent fields in their canonical state in the image copy: cached hashes to
    /// "not computed", caches and JIT links to empty. Runs on the copy, never on live objects.
    pub canonicalize: Option<unsafe fn(NonNull<GcHeader>)>,
    /// Reports the offsets of words that point into the executable (functions, statics).
    pub statics: Option<unsafe fn(NonNull<GcHeader>, &mut StaticSlots)>,
    /// Byte ranges of the object that hold plain data and are never scanned for pointers
    /// (string units, bytes payload, bytecode words).
    pub data: Option<unsafe fn(NonNull<GcHeader>, &mut DataRanges)>,
    /// Rebuilds hash-dependent structure after restore, under the process's hash key.
    pub rehash: Option<unsafe fn(&mut Rt, NonNull<GcHeader>)>,
}

pub struct ExternalImageOps {
    pub plain: PlainImageOps,
    /// Copies each out-of-heap block into the external segment and reports the words that point
    /// to it.
    pub write: unsafe fn(NonNull<GcHeader>, &mut ExternalWriter) -> Result<(), ImageRefusal>,
}
```

Kinds (`abi::ObjKind`) and their policy:

| kind | policy and work |
|---|---|
| `Str` | Plain. Canonicalize: `hash = -1`. Data: its units. `utf16_back` is kept (content-derived) |
| `Bytes` | Plain. Canonicalize: cached hash, if any, to "not computed". Data: payload |
| `BigInt` | Plain if inline (`aux` = limb count); the writer rewrites a wide `Integer` into the inline-limb form the kind already supports, else refuses |
| `List`, `Tuple`, `Range`, `Slice`, `Cell`, `Module`, `BoundMethod`, `SeqIter`, `RangeIter`, `DictIter`, `SetIter`, `Exception`, `Instance`, `FrozenDict`, `Buffer` | Plain. A buffer's words are classified with its owner's reported edges |
| `Dict` | Plain. Rehash: recompute every entry's hash (string keys under the new key; identity-hashed keys at their new addresses; other keys through their type's `__hash__`, which in an image can only be native and side-effect free: the writer refuses a dict whose key type has a Python `__hash__`) and rebuild the index in place in its buffer. Entry order, keys version and layout IDs are kept |
| `Set`, `FrozenSet` | Plain. As `Dict`; a frozenset's cached hash is reset |
| `WeakRef` | Plain. Canonicalize: cached hash reset. The Rust weak table is restored (§8) |
| `Type` | Plain. Statics: `buffer`, `iternext`, `iternext_into`, `iternext_fast`, `lock_enter`, `census_fields`. Rehash: recompute `shared_key_bloom` from `shared_keys`. `version` is kept: `next_type_version` is restored with it |
| `Function` | Plain. Canonicalize: JIT entry links and vectorcall caches to empty. Statics: any native entry pointer |
| `NativeFunction` (and the descriptor families of `descr.rs`) | Plain. Statics: `def` (`&'static MethodDef`) and any `fn` field |
| `Code` | External. Canonicalize: `words` back to the canonical copy (`canon`, serialized code never holds quickened state); `sites`, `jit_entry`, `jit_loops` and `analyses` to null. Write: `block` and `words` go to the external segment. A `pending` unit whose blob is an embedded start-up or library blob becomes a `BLOBS` entry (embedded blob name + SHA-256); the restore recreates one `Arc<BlobImage>` per distinct blob and patches `pending`/`pending_data`. An in-memory `PENDING_UNIT` or `LAZY_JS_UNIT` is prepared before writing, so the image holds no `Arc` into the Rust heap |
| `ByteArray` | External: payload to the external segment; `exports` must be null, else refuse |
| `Generator`, `Coroutine`, `AsyncGenerator` | Refuse (none is live at a capture point) |
| `CObject` | Refuse (C API) |
| `Native` | Per payload type: `NativeObject` gains `const IMAGE: NativeImage` with no default (§7.1) |

#### 7.1 Native payloads

```rust
pub enum NativeImage {
    /// The payload owns no Rust or OS memory: plain words, `Value`s it traces, statics.
    Plain,
    /// The payload is rebuilt: `save` writes a byte record (values through the writer),
    /// `load` constructs `Self` from it at restore (it may allocate Rust memory).
    Rebuilt { save: SaveFn, load: LoadFn },
    /// Bound to this process (fds, threads, libuv handles): only allowed in a slot the owner
    /// registered as process-bound, which the writer empties (§5); elsewhere a refusal.
    ProcessBound,
}
```

`Native::operations` is always a static slot. The restore of a `Rebuilt` payload writes the
newly built `T` into the image's copy of the object. That copy's page then belongs to the
process, so the Rust memory is freed by `release_payload` as usual.

Payloads at the HEAD capture points and their expected policy:

- **Plain:** JS class prototypes, symbols, private brands, `JsReadOnlyMember`, `_abc_data`,
  `_signal._state`, `lazy_import`, regexp wrappers.
- **Rebuilt:** `js.WeakTable`, `js.CollectionTable` (rehashed on load), `RegExpProgram`
  (recompiled from its pattern and flags), `js.Module` records, `ArrayBuffer` and typed arrays
  (backing store copied), `structseq`/enum tables holding Rust vectors.
- **ProcessBound:** `_io` stream objects, `js.Host`, `WriteStream`, `Process`.

`StateKey`/`TypeKey` cells keep their names. A process-wide name→slot registry replaces the
counter, so an image's tables, saved by name, land in this process's slots whatever order the
process assigned them in.

### 8. Image format

Little-endian, 64-bit targets only, every section 8-byte aligned, every mapped segment 64 KiB
aligned in the file (a multiple of the 4 KiB and 16 KiB pages of both targets). The arena layout
follows from the writer compacting objects (below).

```
Header (first 4 KiB of a 64 KiB block)
  magic        b"X2HEAPIM"
  format       u32          bumped on any change of this layout
  profile      u32
  build_id     [u8; 32] + len
  key_digest   [u8; 32]
  heap_base    u64          arena reservation base the objects were laid out for
  reserve      u64          reservation size
  side_base    u64          address the LARGE+EXTERNAL span was laid out for
  anchor       u64          address of `vm::image::ANCHOR` (a static) at write: slide = now - anchor
  exe_range    [u64; 2]     the executable's mapped range at write (diagnostics, scan bounds)
  counts       objects, bytes, chunks, large objects, external bytes, heap relocations,
               static relocations, rehash entries
  sections     [{id u32, flags u32, offset u64, len u64, xxh3 u64}; N]
  header_xxh3  u64
Sections
  KEY       the key record (§4)
  PROBES    the probe log
  CHUNKS    per chunk: {chunk index u32, class u8, used slots u32, alloc/old/release bitmaps}
  SMALL     the arena span: chunk i's used prefix at file offset SMALL + i*256 KiB; the rest of
            each chunk is a file hole (reads as zeros; costs no disk)
  LARGE     image large objects, each page-aligned, with {offset, pages} records in CHUNKS
  EXTERNAL  out-of-heap blocks of External kinds, 16-byte aligned (follows LARGE in one span)
  HEAPREL   one bit per 8-byte word of SMALL+LARGE+EXTERNAL+TABLES: the word holds a heap
            address (raw or NaN-boxed) to which the heap delta is added
  STATICREL sorted u32 word indices (same space) whose word gets the slide added
  REHASH    word offsets of objects needing `rehash`, grouped by kind
  TABLES    typed records of the Rust-side state (below); their value words are in HEAPREL
  BLOBS     embedded blob references {name, sha256} and the words that point at each BlobImage
  EFFECTS   the effect log
  REFRESH   the refresh-hook log {hook name, value words}
  STATS     heap statistics to restore (§11)
```

The writer **compacts**. It gives every imaged object a new address: objects of a size class
are packed from the start of one or more chunks of that class, numbered 0..k from the
reservation base. Large objects are packed page by page in the side span, followed by the
external blocks. Order is the deterministic breadth-first order of §5, so two writers given the
same inputs produce byte-identical images.

A start-up heap spreads 1.3 MB over about 36 classes with one partly used 256 KiB chunk each.
Compaction makes the file about 1.7 MB (py) and 3 MB (js) of data, plus holes, and lets one `mmap`
cover all chunks.

`TABLES` records (one per Rust-side table; each table owner implements `ImageTable { fn save(&self,
w) ; fn load(&mut self, r) }`):

- `RtShared`:
  - `consts` (`Singletons`), `names`, `types` (`BuiltinTypes`), `traceback_type`,
    `lazy_import_type`;
  - `interned`, as a list of strings, rebuilt under the new hash key;
  - `weak` (referent, weakref) pairs, rebuilt;
  - `subclasses` and `weak_lists`;
  - `codecs` (search functions and error handlers);
  - `literal_shapes`;
  - `next_type_version`, `bytes_warning`.

  `method_cache` and `text_scratch` start empty. Hooks, `builtin_methods` and `content_sizes`
  come from the registration phase (§11).
- `Interpreter`:
  - `builtins`, `modules`, `sys_module`, `intrinsics`, `common`;
  - `types` and `states`, by key name;
  - `superseded_types`, `next_function_version`;
  - `natives_initialized` (names), `native_modules` (names; their init `fn`s come from
    registration).

  The `js_*` and `name_cache` caches start empty. Hook fields come from registration.
- The captured thread's per-thread `states`, by key name.
- `Heap`: finalizer registrations.

The writer checks coverage: every value reported by `VmRoots::report` at the capture point
appears in some `TABLES` record. It compares the sets per `Roots::label`, so a forgotten table
fails the write by label.

The decoder never panics: every offset and length is checked against the file size before use,
as `compiler::cache` decodes blobs. The xxh3 of the header and of every section except SMALL,
LARGE and EXTERNAL (about 1–5% of the file) is verified on each restore. The large segments are
verified only in `verify` mode: hashing 3 MB on every start would cost 0.15–0.3 ms. They are
protected by publish-by-rename and the directory's permissions (§3), the same trust as
`__pycache__`.

### 9. Pointer relocation

Words in imaged memory are of four classes. The writer derives the classes per object:

1. **Heap pointers.** The writer runs the kind's trace function in a new `TraceMode::Image`,
   which records the reported edges: values, object pointers, and buffers through
   `Tracer::buffer`. It then scans the object's words, except its `data` ranges. A word equal to
   a reported edge's raw address, its NaN-boxed encoding, or a reported buffer's payload address
   is a heap pointer; its bit is set in `HEAPREL` and its value rewritten to the compacted
   address.
   - Every reported edge must be found in the object's words or in a buffer it reported.
     Otherwise the write fails: the trace function computes an edge the object does not store.
   - A pointer-shaped word that was not reported fails the write too: a NaN-boxed heap value, or
     a raw address of a live object. It is an untraced pointer, which is already a GC bug. Fields
     that hold an address as data are declared in `statics`/`data` and handled explicitly.
2. **Static pointers** into the executable: the slots `statics` reports. As a check, the
   writer scans every word outside `data` ranges against the ranges of every loaded image
   (`_dyld_get_image_header`/`dl_iterate_phdr`). An undeclared word in the executable's range
   fails the write, and so does any word pointing into a system library (libSystem,
   `libicucore`, `libsqlite3`, libc), which a slide of the executable cannot relocate.
3. **External pointers** (into EXTERNAL): reported by `ExternalImageOps::write`. They are in
   `HEAPREL` too, because the side span moves with the heap.
4. **Data:** everything else.

No word may point into the Rust heap: §7 removes every such word or refuses the object.

At restore:

- **Static slide.** `slide = &ANCHOR - header.anchor`. Each word listed in `STATICREL` gets
  `+= slide`. Every static pointer points into the executable, which is one image (system
  libraries are refused by the scan above), so one slide fits them all.
- **Heap delta.** `delta = actual heap_base - header.heap_base`. When it is zero (the fixed-base
  path, §10) nothing is done. Otherwise each `HEAPREL` word gets `+= delta`. The side span has its
  own delta, applied to words pointing into it (the writer keeps one bitmap per target span).
  Adding to the word moves the 47-bit address of a NaN-boxed value without touching its tag,
  because both bases are below `2**47` and the image fits below the limit (checked).

### 10. Restore

`Interpreter::restore(config, &ImageFile) -> Result<Box<Interpreter>, RestoreError>` replaces
`Interpreter::new` + `configure` + `install_with_options` (+ `startup` up to the capture point,
+ `ensure_installed`) in `run_program`, `interpreters::create` and the worker path. Steps:

1. **Open and check** (`vm::image::ImageFile::open`).
   - `open(O_RDONLY|O_CLOEXEC)` and `fstat` (owner, mode, size).
   - `mmap(PROT_READ, MAP_PRIVATE)` of the whole file.
   - Check the header, the section checksums, the build id and the key digest.
   - Replay the probe log.

   Any failure returns `Stale`/`Corrupt`, before anything else changes.
2. **Registration phase.** `Rt::register_kinds`, hooks, and `register` of every builtin
   installer. Each installer is split into `register` (pure Rust, no heap allocation) and the
   rest. In debug builds, allocating before step 5 panics.
3. **Heap** (`gc::Heap::restore`).
   - Reserve the arena reservation at `heap_base`: hint and verify on macOS,
     `MAP_FIXED_NOREPLACE` on Linux ≥ 4.17, hint and verify on older kernels. The side span is
     mapped at `side_base` the same way.
   - **Fixed-base path** (the first interpreter of the process, which gets `0x1000_0000_0000`
     as the writer did): `mmap(MAP_FIXED|MAP_PRIVATE, PROT_READ|PROT_WRITE, fd, SMALL)` over
     chunks 0..k inside the reservation, which the heap owns, so `MAP_FIXED` is safe. Then
     `mmap` the side span the same way. Two `mmap`s; pages fault in copy-on-write as they are
     touched.
   - **Relocated path** (a second interpreter or a worker, or a base that is taken): the same two
     private file mappings at the addresses the heap got. `HEAPREL` is applied, which writes
     every touched page.
   - Each mapping exposes its provenance (`Mapping` rule, V7).
   - Arena descriptors are built from `CHUNKS`: bitmaps copied, `young = false`, the class's free
     list positioned after the used prefix. The image large objects are registered in
     `LargeObjects` as one pool-chunk-like range. The heap records the image spans
     (`Heap::image_spans`).
4. **Static slide** (`STATICREL`).
5. **Rust tables** (`TABLES`), `BLOBS` and `Rebuilt` native payloads.
6. **Rehash** (`REHASH`) under the process's hash key, which `RtShared::new` chose as today:
   - every dict and set index;
   - type blooms;
   - the intern table;
   - JS collection tables.

   String hashes are computed on demand and cached as the dicts need them.
7. **Statistics** (`STATS`).
8. **Effects**, then **refresh hooks**, in recorded order.

   `run_program` then continues exactly as today from `capi::pyos::publish_hash_secret`:
   `napi::install`, `jit::install`, `refresh_builtin_module_names`, the remote-debugging listener,
   profiles, crash attach, the target.

A `RestoreError` before step 8 drops the half-built heap and falls back to `Interpreter::new`,
the cold path. Step 8 is the cold path's own code, so its errors are reported as the cold path
reports them.

### 11. GC integration

- **Headers.** The writer stores `gc = OLD | WATCH` in every imaged header, never `REMEMBERED`
  or `FINALIZED`. The side bitmaps mark every used slot allocated and old. The release bitmap is
  set for kinds with a release function.
- **Barriers.** The `WATCH` invariant holds from the first store (old and not remembered), so the
  remembered set and cards start empty and are correct.
- **Ordinary old objects.** Majors mark and sweep imaged objects like any old object. An imaged
  object that becomes garbage is freed, its weakrefs are cleared and its finalizer runs, as in a
  cold run. They are not frozen, not immortal and not extra roots. `gc.freeze()` treats them like
  any other object.
- **Pacing.** The image's bytes count as old bytes. `size_after_major` and `major_floor` start
  as a cold start leaves them, and `STATS` restores `HeapStats` counters and the generation
  log as recorded before the writer's capture collection.
- **Memory outside the heap.** The external segment is never freed piecewise. The release
  functions of `Code`, `ByteArray` and `Native` check `Heap::in_image_external(ptr)` (two
  compares) before freeing. Any resize of such memory allocates a new block and copies. Dead
  imaged code keeps its pages mapped; they are file-backed, clean unless written, and freed when
  the heap is dropped.
- **Chunk release.** An empty image chunk that the sweep would decommit is replaced by an
  anonymous mapping (`mmap(MAP_FIXED|MAP_ANON)`), so a reused chunk is zeros and no file page
  stays referenced. When a heap is dropped, its image spans are unmapped, and its reservation
  enters the `SPARES` pool only after its image chunks are replaced the same way.
- **Verification.** `Heap::verify` runs after every restore in debug builds, and with
  `--gc-verify` in release builds. `--gc-stress` disables images (§4); the restore tests run it on
  restored heaps directly.
- **Fork.** Private file mappings are copy-on-write across `fork`, like the rest of the heap.

### 12. Validation

- **Writer self-check (always).** Before publishing, the writer restores the image it just
  serialized into a second heap, by the relocated path with a fresh hash key. It skips refresh
  hooks, since the writer's own heap is pre-refresh too. Then it compares the graphs (below).
  Every published image has round-tripped once.
- **`X2_HEAP_IMAGE=verify` (any build).** The process restores from the image. It also builds a
  cold interpreter in the same process, in a separate heap with the restored interpreter's hash
  key forced into it, and runs both through refresh. Then it compares the two:
  - **Pairing:** paired walks from the paired root lists: the `TABLES` record order, states and
    types by key name, the intern table as a set.
  - **Per pair:** same kind, paired type, same size and layout. Non-pointer words are equal,
    excluding header `gc` bits, `canonicalize`d fields (cached hashes are compared after forcing
    both) and fields declared address-as-data. Pointer words point to paired objects; static
    words are equal; external blocks have equal bytes.
  - **Dicts and sets:** compared entry by entry, in order, hashes included.

  The first difference prints with both root paths and exits with status 70.
- **Differential environment test** (`cargo x heap-image check`, CI on macOS and Linux). For each
  profile it writes an image under environment A, then runs `X2_HEAP_IMAGE=verify` under
  environment B. B differs from A in cwd, `environ`, argv, `TZ`, `LANG`, `PYTHONHASHSEED`, umask,
  and stdio (tty versus pipe versus file). A stale or missed refresh shows up as a difference.
  Also run with `X2_HEAP_IMAGE=relocate`, which forces the relocated path.
- **Behavioural gates.** These run with images on (the default once a stage ships): the
  CPython-test subset the start-up phases gate on, `test_site`, `test_os`, `test_sys`,
  `test_interpreters`, the worker tests (ADR 0194), and the PLB programs' output checks.
- **Robustness.** Image fuzzing: truncation at every section boundary, bit flips in headers and
  tables, and a wrong build id. Each must take the cold path, never crash.

### 13. Subinterpreters and JS workers

- **Same mechanism.** `interpreters::create` gains a `profile` argument. `_interpreters.create`
  passes `sub`. The worker path gets a native `internal:worker` `createInterpreter()`, which
  creates a normal registered subinterpreter with profile `sub-js`. `worker_threads.ts` calls it
  instead of `_interpreters.create()` and keeps `_interpreters.exec`/`destroy`. Then
  `_x2.run_js_worker`'s `ensure_installed` finds the runtime installed and returns at once.
- **Relocated path.** Each subinterpreter's heap gets its own reservation, so its restore takes
  the relocated path. Every restore maps the file privately, so parallel workers share the page
  cache's copy of the file and copy only what they write.
- **Process-wide cache.** A per-process `Mutex<HashMap<Profile, Arc<ImageFile>>>` keeps each
  profile's opened, header-checked file and parsed sections. Later interpreters skip the open,
  checksum and table parsing.
- **Probe log per restore.** The probe log is replayed on every restore (12 µs for 20 paths), so
  a subinterpreter sees the file system exactly as a cold `create` would.
- **Refresh for subinterpreters.** The interpreter id `StateKey`, `Config` flags and `whence`, the
  private OS state (ADR 0207), the standard streams, and no signal effects (main interpreter
  only, as now). The worker's channel, `workerData` and `process.argv` are set by
  `run_js_worker` after the capture point, unchanged.
- **Expected effect.** A worker's set-up drops from about 6 ms of CPU to about 0.6–0.8 ms:
  - restore of a ≈3.5 MB `sub-js` image by the relocated path: copy-on-write of the touched
    pages ≈0.3 ms, `HEAPREL` ≈0.04 ms, rehash ≈0.08 ms;
  - refresh ≈0.1 ms;
  - thread creation and the worker script.

  16 workers in parallel then come up in about 3 ms instead of 13–15 ms (`/tmp/hs/wn.js 16`).
  Together with the main process's saving (§16), `wk.js` should drop from 39.4 ms to about
  **22–25 ms** [INFERENCE]. That meets the ≤25 ms target. The 40 message rounds and the exits are
  unchanged.

### 14. Linux and macOS

| | macOS arm64 | Linux x86-64 (PLB) |
|---|---|---|
| build id | `LC_UUID` via `_dyld_get_image_header(0)` | `NT_GNU_BUILD_ID` via `dl_iterate_phdr`; fallback `(dev, ino, size, mtime)` of `/proc/self/exe` |
| slide | `&ANCHOR - anchor` (equals `_dyld_get_image_vmaddr_slide(0)` plus the link-time delta) | same (PIE); 0 for a non-PIE build |
| fixed reservation | `mmap` with hint, verify | `MAP_FIXED_NOREPLACE` (≥ 4.17), else hint and verify |
| page size | 16 KiB; read fault ≈0.43 µs and copy-on-write fault ≈2.2 µs per page (measured, `/tmp/hs/rb`) | 4 KiB (64 KiB alignment in the file also covers 16 KiB/64 KiB arm64 kernels); read faults batched by fault-around (16 pages); copy-on-write ≈0.5–1 µs per 4 KiB page [INFERENCE] |
| VM map entries | ≤ 3 mappings per image (copied at `fork`; see `COMMIT_CHUNKS`) | same |
| sparse file | APFS holes | ext4/xfs/btrfs holes; on a file system without holes the tails cost disk, not memory |
| unsupported | – | Windows and emscripten take the cold path (no `Mapping` file support) |

### 15. Fallback

| condition | result |
|---|---|
| no image file | cold path; spawn the writer (§3) |
| `.no` refusal record for this key | cold path, no spawn |
| key digest, build id or format mismatch; probe log differs | cold path; spawn the writer (the stale file is replaced on publish) |
| corrupt header or table checksum, bad bounds | cold path; the file is unlinked, the writer spawned |
| fixed base unavailable | relocated path (still a restore) |
| `RestoreError` during steps 2–7 (out of memory, `Rebuilt` load failure) | heap dropped, cold path; reported by `--cache-stats` and `--heap-image=info` |
| `X2_HEAP_IMAGE=0` | never read or write images |

`--cache-stats` gains one line: `heap-image <profile> hit|relocated|miss|stale:<reason>|refused:<reason>|off`.

### 16. Budget

The image replaces 3.1 ms (py) and 5.3 ms (js, or about 3.6 ms once `site` leaves the JS path) of
rebuilt state. Its own cost:

| step | py (≈1.7 MB, fixed base) | js (≈3 MB, fixed base) | evidence |
|---|---|---|---|
| open, `fstat`, `mmap` file, header and table checksums, key | 0.03 | 0.04 | `mmap` 10–25 µs (`rb`); xxh3 of ≤200 KB tables |
| probe log (≈20 / ≈8 `stat`s) | 0.015 | 0.01 | 20 `stat`s = 12 µs (`st`) |
| registration phase | 0.02 | 0.03 | [INFERENCE] no allocation, table writes |
| two `mmap`s, arena descriptors and bitmaps (≈36 chunks) | 0.03 | 0.04 | [INFERENCE] |
| static slide: ≈3,000 / ≈4,500 words, ≈29 / ≈40 pages copy-on-write (descriptors and types) | 0.07 | 0.10 | 2.2 µs per copy-on-write page; 5,000 relocations = 13 µs (`rb`) |
| Rust tables, intern table (≈2,500 / ≈4,000 strings) | 0.03 | 0.05 | [INFERENCE] |
| rehash: ≈8,300 / ≈16,000 entries, ≈1,900 / ≈3,500 key hashes, ≈35 / ≈60 pages copy-on-write | 0.11 | 0.18 | SipHash over 4,166 strings = 21 µs, index rebuild of 8,300 entries = 6 µs; 16,000 entries = 13 µs (`rb`) |
| read faults of other touched image pages | 0.02 | 0.03 | 0.43 µs per page |
| effects + refresh: argv, `environ` (`posix` + `os`), streams, signals | 0.08 | 0.10 | [INFERENCE] |
| JS-only refresh: `process`, loop, `Math.random`, ICU locale | – | 0.05 | [INFERENCE] |
| `tzset` effect if `py:time` is in the JS profile | – | (0.19) | startup.md §3 |
| `setlocale` effect, unless made lazy (startup fix 12) | (0.13) | (0.13) | startup.md §3 |
| **total** | **≈0.40** (+0.13) | **≈0.60** (+0.32) | |

Py meets the ~0.4 ms budget once `setlocale` is lazy. JS needs two more things for 0.4 ms:

- the lazy `node:process` dependencies (startup fix 4), which take `py:time` off the bootstrap;
- stage 6's page-grouping work:
  - the writer places objects that the restore writes (descriptors, types, dict buffers and
    their key strings) in their own chunks, so the static slide and rehash touch the fewest
    pages;
  - the static slide and rehash run over contiguous ranges.

Expected net effect against HEAD, this harness:

- `empty.py` ≈ −2.5 ms;
- `empty.js` ≈ −4.5 ms with `site` in the profile, or −3.2 ms on top of the lazy-`site` change;
- each worker ≈ −5 ms of CPU.

### 17. Code layout

| crate | new or changed |
|---|---|
| `pal` | `memory::map_file_fixed(fd, offset, len, at)`, `memory::reserve_at(addr, len)` (`MAP_FIXED_NOREPLACE`/hint), the executable's build id and anchor slide |
| `gc` | `image.rs`: `ImagePolicy`, the `KindOps::image` field, `TraceMode::Image`, `Heap::restore`, image spans, `in_image_external`, anonymous remap of image chunks on release and on `SPARES` return; `Heap::image_census` for the writer (classification, compaction, `HEAPREL`/`STATICREL`) |
| `objects` | `image.rs`: the per-kind operations of §7, `NativeImage`, `ImageTable` for `RtShared` (`runtime.rs`), intern rebuild (`intern.rs`), rehash for dict/set/type (`dict.rs`, `set.rs`, `typeobj.rs`), `register`/build split of `Rt::bootstrap` (`typeops.rs`) |
| `vm` | `image/`: the profiles, key and probe log, `ImageFile`, the writer driver (canaries, censuses, canary scan, the effect and refresh registries), `Interpreter::restore`, `ImageTable` for `Interpreter` and `ThreadState`; name→slot registry (`registry.rs`); `Code` external ops (`code.rs`); JS natives' `NativeImage` (`js_runtime/*`); `interpreters::create(profile)`; worker `createInterpreter` |
| `builtins` | refresh hooks and effects of `sys`, `posix`/`os`, `io`, `signal`, `locale`, `time`; `register` halves of `install_with_options` and the stdlib modules |
| `cli` | `run_program` tries `Interpreter::restore` first; `--heap-image=write|prime|info`; the detached writer spawn; `--cache-stats` line |
| `lib/ts/node/worker_threads.ts` | `natives.createInterpreter()` instead of `_interpreters.create()` |
| docs | docs/contracts/gc.md (image spans, release rule, `ImagePolicy`), docs/contracts/objects.md (per-kind operations, `NativeImage`), docs/contracts/caches.md (the image cache and its key), docs/contracts/vm.md (effects and refresh hooks, capture points), docs/design/subinterpreters.md (profiles) |

### 18. Risks

1. **A forgotten Rust-side table.** Its values would dangle or vanish after a restore.
   - The `TABLES` coverage check (§8) compares against the root report label by label.
   - The writer self-check and verify mode catch anything outside reported roots that changes
     behaviour.
2. **An environment value captured and not refreshed.** The image would be right on the writer's
   machine and wrong elsewhere.
   - The canaries catch strings.
   - The differential test catches values derived from them (numbers, booleans, chosen code
     paths).
   - The key is conservative: all `PYTHON*`/`X2_*`, `HOME`, uid equality.
   - Residual risk: an environment value that no varied input of the differential test covers.
     The table in §6 is the review checklist for every new start-up module.
3. **A missed process side effect** (a signal handler or locale not set after restore). The
   censuses make it a write error. They cover only the listed resources; a new kind of process
   state needs a census.
4. **A stale image** (a source edited within the timestamp tick, a new `.pth`, a changed user
   site). The probe log with `ctime`-tick refusal, the content digest of read files, and the
   conservative key cover these. The cold path also checks embedded start-up blobs byte by
   byte; the image path relies on `stat` stamps, the same policy as the code cache (ADR 0195).
5. **Hash-dependent state not rebuilt.** Lookups would fail silently.
   - Canonicalized cached hashes and per-kind `rehash` cover the known cases.
   - Verify mode runs with a different seed, and the relocated path moves identity hashes.
   - A user-defined `__hash__` in an imaged key is refused.
6. **A static pointer not slid.** It would crash on first use. Typed `statics` plus the
   executable-range scan make an undeclared one a write error.
7. **Rust-heap memory inside an imaged object.** It would cause a double free or a crash.
   - Only kinds with a release function can own such memory, and they are External or Refuse.
   - `NativeImage` has no default, and `ProcessBound` objects outside registered slots are refused.
8. **Truncation of a mapped image by another process** would `SIGBUS`. Images are only renamed
   into a private 0700 directory and never truncated by x2. A user truncating the file is the
   only path, the same exposure dyld has to the executable. The crash handler names the faulting
   mapping.
9. **GC invariants wrong in a restored heap** (bitmaps, ages, `WATCH`, release bits) would cause
   use-after-free. `Heap::verify` runs after every restore in debug builds and with `--gc-verify`,
   and the restore tests run under stress collection.
10. **Ephemeral or read-only cache.** Every run would be a cold miss that spawns a writer (CPU in
    parallel to the program). The writer is spawned only when the cache root is writable; `.no`
    records stop refusals from respawning; `X2_HEAP_IMAGE=0` turns images off; the spawn costs the
    parent one `posix_spawn`.
11. **Concurrent writers and readers.** `O_EXCL` locks, temporary file and rename. Readers map
    whole files that are never modified.
12. **Introspection differences.** `id()` values and `gc.get_objects()` order (address order)
    differ from a cold run's. Neither is fixed today across x2 versions, and CPython gives neither
    guarantee. `gc` counters are restored (§6). Restored code starts unquickened and cold, as
    freshly loaded code does.
13. **Maintenance load.** Every new kind, native payload, Rust table, start-up module or process
    effect needs an image decision. The required `ImagePolicy`/`NativeImage`, the coverage check
    and CI's differential test make a missing decision fail loudly rather than misbehave.
14. **Interaction with concurrent start-up work.** The JS profile's contents follow the lazy-`site`
    and lazy-`node:process` changes. Code-object or layout changes are covered by the build id,
    and need no format bump unless the image format itself changes.
15. **Security.** The image is never executable memory. Its trust equals `__pycache__`'s: a user
    who can write the cache directory can already replace bytecode. The decoder bounds-checks
    every table.

### 19. Stages (each shippable on its own; the cold path stays the default until its stage ships)

1. **Groundwork, dormant.**
   - `ImagePolicy` for every kind, `NativeImage` for all 52 payload types, and the name→slot
     registry.
   - `TraceMode::Image`, the in-memory writer and the relocated restore.
   - `X2_HEAP_IMAGE=roundtrip`: build cold, write to memory, restore into a second heap, compare.
   - No file and no default use.
   - Tests: a round trip of each kind; refusal paths; the coverage check failing on a planted
     table; dict/set/type rehash under a different key; `Heap::verify` on a restored heap with
     stress collections afterwards.
2. **`py-nosite` on disk** (relocated path only).
   - Key, probe log, file format, detached writer, `--heap-image=write|prime|info`, censuses,
     canary scan, writer self-check.
   - Effects and refresh hooks for `sys`, `posix`, `io` and `signal`; the `register` split of the
     installers.
   - `--cache-stats` line; `cargo x heap-image check` in CI.
   - Ships `x2 -S`: 4.39 → ≈3.3–3.4 ms.
3. **`py`.**
   - `site` and its modules, `site.main()` under the probe log, the `os.environ` refresh, the
     user-code refusal.
   - The fixed-base mapping path.
   - Ships `x2 FILE.py`: 6.5–7.0 → ≈4.0–4.5 ms (≈3.0 ms after startup fixes 1, 6, 7, 9, 10 and 12).
4. **`js`.**
   - `NativeImage::Rebuilt`/`ProcessBound` for the JS natives, `Code` with embedded `BLOBS`
     references.
   - JS refresh hooks (`process`, loop, PRNG, ICU, time origin) and the `tzset` effect.
   - Ships `x2 FILE.js`: 9.1 → ≈4.6 ms (≈3.1 ms with startup fixes 1, 3, 4 and 5).
5. **`sub` and `sub-js`.**
   - `interpreters::create(profile)`, the process-wide `ImageFile` cache.
   - The worker's `createInterpreter`, subinterpreter refresh hooks.
   - Ships `_interpreters.create` and `node:worker_threads`: `wk.js` 39.4 → ≈22–25 ms.
6. **Budget work.**
   - Page grouping of objects the restore writes.
   - A process-wide pre-slid template for relocated restores (one copy-on-write source per process
     instead of sliding per worker).
   - Evaluate `MAP_POPULATE` on Linux for the pages every restore touches.
   - Brings the js restore toward 0.4 ms.

### 20. How to verify

HEAD (`/tmp/x2-head/x2`) figures are from `local://startup.md` §2 and this ADR's measurements.
Expected figures are for the stage that ships each profile, before the other start-up fixes.

```sh
cd /tmp/plb/t1
N=60 python3 bench.py      # HEAD: -S empty.py 4.39, empty.py 6.50–7.02, empty.js 9.14 ms
                           # expected: -S ≈3.3–3.4 (stage 2), empty.py ≈4.0–4.5 (stage 3), empty.js ≈4.6 (stage 4)
python3 ins.py '[["pyS",["X2","-S","empty.py"]],["py",["X2","empty.py"]],["js",["X2","empty.js"]]]'
                           # HEAD: 55.4 / 75.2 / 104.4 M instructions
                           # expected: ≈46 / ≈48 / ≈52 M (restore ≈2–3 M instead of ≈27–52 M rebuilt)
X2 --cache-stats empty.py 2>&1 | grep heap-image    # expected: "heap-image py hit"
X2 --heap-prof-md empty.py >/dev/null 2>&1         # HEAD 10,019 objects / 1,325,296 bytes; expected the
                                                    # same object count after a restore
X2_HEAP_IMAGE=verify X2 empty.py; echo $?           # expected 0 (70 on the first difference)
X2_HEAP_IMAGE=relocate X2 --gc-verify empty.js      # relocated path, verified heap
cd /tmp/plb && for i in $(seq 20); do /usr/bin/time -p X2 wk.js; done   # HEAD 39.4 ms (Main); expected ≈22–25 ms (stage 5)
X2 /tmp/hs/wn.js 16        # HEAD: 16 workers up in 13.1–15.2 ms (loaded machine); expected ≈3–4 ms
cargo x heap-image check   # differential environment test, every profile, macOS and Linux
```

## Evidence

- **Start-up phases:** `local://startup.md` §2–§3 (xctrace, `tl.py` markers, instruction
  counts). Rebuilt state is 3.14 ms of empty.py's 6.5–7.0 ms, and 5.30 ms of empty.js's 9.14 ms.
- **Heap contents at the capture points:** `x2 --heap-prof-md` on HEAD, Context table: 10,019
  objects / 1.33 MB (py), 17,123 / 2.25 MB (js), 5,310 / 0.68 MB (`-S` py), 13,795 / 1.73 MB (`-S`
  js). `--gc-stats`: `promoted=10020` (py) and `11510` (js), the same live sets. The js
  run has one minor GC.
- **Hashed containers (py):** 6,946 dict entries, 1,320 set entries, 1,871 distinct string keys,
  66,480 key bytes (`/tmp/hs/rh.py` under x2).
- **Code memory outside the heap:** about 300 KB in 376 code objects (py, `/tmp/hs/ext.py`).
- **Restore costs** (`/tmp/hs/rb.c`, M4 Max, macOS 16 KiB pages, best of 50; the machine was
  loaded, load average 15–25):

  | operation | 1.4 MB image | 2.3 MB image |
  |---|---|---|
  | SipHash-1-3 over 4,166 / 6,677 strings averaging 12 bytes | 21 µs | 33 µs |
  | rebuild of 8,300 / 16,000 index entries | 6 µs | 13 µs |
  | `mmap` `MAP_PRIVATE` of the file | 10–18 µs | 17–25 µs |
  | read fault of every page | 37 µs (86 pages) | 64 µs |
  | copy-on-write of every page | 183–198 µs | 286 µs (best) |
  | 5,000 / 9,000 relocations on written pages | 12 µs | 21–30 µs |
  | `pread` into anonymous memory | 116 µs | 238 µs |
  | `memcpy` into fresh anonymous memory | 85–97 µs | 148–158 µs |

  Touching only the pages a restore must write is the point of the fixed-base mapping. The
  relocated path pays about the full copy-on-write column.
- **Probe log:** 20 `stat`s of the `py` profile's paths take 12 µs (`/tmp/hs/st.c`).
- **Fixed heap base today:** `gc::mapping::HINTS[0] = 0x1000_0000_0000` and `NEXT_HINT`, so a
  fixed image base gives up no address randomization that exists today.
- **Workers (loaded machine):** HEAD `new Worker` → first message 5.4–8.1 ms; 16 workers up in
  13.1–15.2 ms; Bun 12.5 ms; their exits 1.5–2.0 ms (`/tmp/hs/wn.js`). Main: `wk.js` 39.4 ms
  against Bun's 33.8 ms.
