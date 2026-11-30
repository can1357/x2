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
