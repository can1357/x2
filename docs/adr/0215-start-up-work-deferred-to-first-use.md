# 0215 — Start-up work deferred to first use

## Context

Every PLB program runs as a fresh process, so start-up is part of every time. Measured on the
HEAD binary (Apple M4 Max; `local://startup.md`, `/tmp/plb/t1/bench.py`), `x2 empty.js` took
9.1 ms and `x2 empty.py` 6.6 ms. A good part of that is work done for every process that most
programs never use:

- A JS/TS main imports Python's `site` (1.3–1.7 ms: `os`, `_collections_abc`, the site
  directories, `.pth` files, `sitecustomize`), which Bun does not have.
- `node:process` imports `py:time` (`tzset` and the time-zone notifier, ≈0.5–0.7 ms),
  `internal:mock-clock` and `internal:napi` at load, though only `hrtime`, `uptime` and `dlopen`
  use them.
- The JS runtime's types, prototypes and Node globals (≈3 MiB that all stay alive) overflow the
  2 MiB first nursery: every JS start runs one minor collection (≈0.45 ms) that frees nothing.
- `setlocale(LC_CTYPE, "")` loads the locale tables (≈0.13 ms on macOS).
- The remote-debugging channel (ADR 0122) creates `/tmp/x2-<uid>`, binds, listens and lists the
  directory for stale sockets on the main thread.
- Smaller items: `FileFinder` listings of the standard library for modules CPython freezes; a
  listing of every ancestor directory to look for `tsconfig.json`/`jsconfig.json`; the current
  directory and the executable's `realpath` asked for several times; the standalone payload
  check opening and parsing the executable.

## Decision

1. **`site` of a JS main waits for Python** (`program::SITE_PENDING`). For a `TypeScript`/
   `JavaScript` main (`Target::JsSource`, or a script with a JS extension) start-up still sets
   `sys.executable` and friends, faulthandler and tracemalloc, but leaves `import site` and the
   `sys.path[0]` entry pending. `program::ensure_site` runs both, once and in the same order,
   before the first thing that could observe them:
   - an import of a module that is neither built in nor one `site` imports itself before reading
     `sys.path` (`os` and its dependencies: frozen-stdlib members that `sys.path` never supplies),
     checked in `import::load_module_named`;
   - a `py:` import by JS code outside the library (`import`, `import()`, the bare-name Python
     fallback) and any `require("py:…")`;
   - a `.pyc` or directory main and interactive mode (`-i`).
   A failure is fatal as at start-up: the same report, then the process exits with its status.
   The library's own imports of built-in modules (`py:sys`, `py:posix`) do not run `site`.
   A `node:worker_threads` worker's interpreter defers the same way: `internal:worker`'s
   `createInterpreter` calls `_interpreters.create()` under `program::create_deferring_site`,
   and `start_subinterpreter` leaves `site` and `sys.path[0]` pending; there a failure raises
   the exception instead of ending the process. Other subinterpreters
   (`concurrent.interpreters`, the C API) import `site` at creation as CPython's do.
2. **`node:process` loads `py:time`, `internal:mock-clock` and `internal:napi` on first use**
   (`hrtime`, `hrtime.bigint`, `uptime`, `dlopen`). Its properties, their order and descriptors
   do not change. The library otherwise imports only built-in modules on its common paths, so
   an ordinary JS program never runs `site`: `node:os`'s libuv queries (`uptime` and `freemem`
   on macOS, `cpus` on macOS, `networkInterfaces`) are natives (`internal:node/os`) instead of
   `ctypes` calls; `Bun.isMainThread` reads `_thread` instead of `threading`; `fetch` loads
   `node:https` (Python's `ssl`, the CA store) only for an `https:` URL; `Bun.sql` loads its
   SQLite adapter (`_sqlite3`, which imports `functools`) only for a SQLite connection;
   `linecache` (for `node:assert`) is site-independent like `os`.
3. **A start-up nursery** (`gc::Heap::set_startup_nursery`): until the first collection the
   nursery budget is at least 8 MiB once the JS runtime installs, then the adaptive budget applies
   alone. Heap limits and `--gc-stats` keep their meaning; a fixed nursery (`X2_NURSERY_KB`)
   ignores it.
4. **`LC_CTYPE` is set from the environment on first need** (`program::ensure_ctype_locale`, the
   builtins' `locale::startup_locale`): `_locale`, the locale encoding (streams outside UTF-8
   mode, `encoding="locale"`), `time.strftime`, and before native code runs: `capi::init`
   (C extensions, `readline`/`curses` and their line editor), `ctypes.dlopen`, Node-API addons,
   `bun:ffi`. Amends ADR 0084's "Locale" item.
5. **The remote-debugging socket is bound on the listener thread** (amends ADR 0122 §1). Start-up
   creates the socket's descriptor (so the program never races it for descriptors, and a fork
   closes it as before) and starts the thread, which creates the directory, binds and listens.
   Exit waits for a bind in progress and removes the bound socket file as before. An inspector
   that finds no socket for a process younger than one second retries until it is that old
   (`channel::connect`), and removes stale socket files of dead processes, which targets no longer
   do (that would open a directory concurrently with the program).
6. **Smaller items.**
   - A frozen-stdlib module's spec comes from one `stat` of `<stdlib>/<name>.py` (x2's own
     module first, ADR 0165); the directory's finder lists it only when the file is missing.
     Loader, origin and `cached` are the finder's.
   - `tsconfig.json`/`jsconfig.json` in an ancestor directory not listed yet is looked up with
     one `stat` (`getattrlist` on macOS, which also confirms the spelling); the directory is
     listed only for a hit the kernel does not confirm (`dirs::Probes::is_file_sparse`).
   - The command line's current directory travels in `Invocation::cwd` to `configure`; the
     running binary and its `realpath` are read once per process (`program::real_executable`,
     shared with the crash handler).
   - `standalone::load` tells a plain runtime from a standalone image from memory, opening the
     file only for an image: on macOS by the trailer at the end of the string table in the
     mapped `__LINKEDIT`; on Linux, where the overlay is not mapped, by a byte of read-only data
     (`standalone::elf::MARK`) that `standalone::write` sets in each image it writes, at the file
     offset its `PT_LOAD` segment gives.
7. **Node's `process` and `Buffer` are host globals that load on first use** (`lazy_globals`),
   instead of `internal:bootstrap/node` loading `node:process` and `node:buffer` for every JS
   program (the module is gone). They keep what the bootstrap gave them, which are Bun's
   attributes too: writable, enumerable, configurable data properties, listed right after the
   language's globals (`lazy_globals::order_reserved`, from the keys present when they were
   reserved) whether loaded or not and whatever loaded first, until deleted; `for … in` and
   `Object.defineProperty` see host globals not loaded yet as existing properties. A child
   given an IPC channel (`NODE_CHANNEL_FD`) still loads `process` at start-up, which sets the
   channel up. `node:process` loads `node:buffer` only to write a string in a non-UTF-8
   encoding, and `internal:errors` and `internal:event-target` load `internal:util/inspect`
   only to format a value into a message. These modules used to load before any program code;
   now their first load can follow a program that replaced `Object.defineProperty`,
   `Symbol.for` or a prototype method. What they call while loading comes from
   `internal:primordials`, which the runtime loads at start-up (Node's primordials): the
   realm's own intrinsics, captured before program code runs. Their top-level loops index
   arrays instead of iterating them, which would consult `Array.prototype[Symbol.iterator]`.
   The fixture `js_globals/late_library_intrinsics.js` records every intrinsic call library
   code makes while they load. Every other library module follows the same rule, since any of
   them can first load after program code: `cli/tests/library_intrinsics.rs` imports each one
   in a fresh process with every replaceable intrinsic method of the standard objects wrapped,
   and fails on a call from library code. Collections built from literals use
   `SafeSetOf`/`SafeMapOf`, which never consult the array iterator or `add`/`set`.
8. **`Bun` members load their modules on first use.** Reading `Bun` used to load every module
   behind its members (`internal:bun/glob`, `sql`, `serve`, `shell`, `spawn` and some 25 more:
   ≈2.2 MB of live heap for `Bun.version` alone, ≈1.3 MB in the pi TUI benchmark, which reads
   only `Bun.hash` and `Bun.stringWidth` of them). Such members are now lazy data properties
   (`natives.lazyProperty(object, key, compute, writable, enumerable, configurable)`,
   `properties::define_lazy`): the key takes its place in the key order with its attributes at
   once; its descriptor table entry holds `compute` with the flags `ACCESSOR | LAZY`, so every
   cache and compiled read that declines accessors declines it too, and `properties::own`,
   which every read, store and reflection of the key reaches, computes the value and stores it
   in place as an ordinary data property (no entry moves, no compiled code is invalidated).
   Attribute-only questions (`in`, `Object.keys`, `for … in`, `delete`) leave it pending
   (`properties::own_attributes`). The `bun` module's matching named exports are lazy exports
   computing the same value, so `Bun.Glob` and `import { Glob } from "bun"` stay one object.
   `natives.builtin(name, true)` gives a library module's namespace even when it has a
   `default` export.
9. **Smaller start-up costs of every script.**
   - A build-tree binary finds its C modules in its own `vm` crate's `OUT_DIR` (one `stat`)
     before listing `<profile>/build` (`BuildTree::dynload`).
   - A JS main's real path is confirmed with one `getattrlist` on macOS when it is spelled as
     the kernel spells it (`js_runtime::real_path`) instead of `realpath` walking each
     component.
   - The script path's importer check (`python DIR`, `python app.zip`) answers "not a zip
     file" without creating the `ImportError` the zip hook raises.
   - `posix.environ` is filled from the process environment into a dict of its size, and
     `process.env`'s object is built natively (`natives.environment(posix.environ,
     builtins.list)`) with the key order, decoding and property sets of the JS loop it
     replaces.
   - Not done: a Python main's heap teardown at exit (≈0.025 ms of releases whose native drops
     have effects, such as SQLite closing its WAL files, and ≈0.02 ms of unmapping), the
     crash handler's installation (≈0.1–0.2 M instructions, within measurement noise), and a
     parsed copy of the environment for x2's own lookups (≈0.1 M at 300 variables, for a second
     source of truth that native code could make stale).

## Consequences

- `empty.js` loses `site`, the start-up minor collection, `py:time`, the locale load and the
  socket setup; `empty.py` the listings, the locale load, the repeated path lookups and the socket
  setup. `x2 --gc-stats empty.js` reports `minor=0`.
- A JS program that never reaches Python does not run `site`, `.pth` files or
  `sitecustomize`/`usercustomize`; one that does sees them before its first Python import, with
  the same `sys.path`. `-X importtime`/`-v` show `site` at that point.
- JS programs whose first nursery outgrows 2 MiB hold up to 8 MiB before their first collection.
- An inspector attaching within a second of a target's start may wait for its bind; one attaching
  to a non-x2 process that started less than a second ago reports the failure up to a second
  later.
- Subinterpreters other than JS workers still import `site` at creation.
- Reading `Bun` loads only `internal:bun/bun` and its few eager dependencies; each member's
  module loads with the first read, store or reflection of a member from it (or of the
  matching named export of `bun`). `Bun`'s keys, their order and attributes are unchanged.
- A JS program that never touches `process` or `Buffer` loads neither `node:process` nor
  `node:buffer`; `for … in` over the global object now also yields the other enumerable host
  globals not loaded yet (`Bun`, `BuildMessage`), as `Object.keys` already did.
