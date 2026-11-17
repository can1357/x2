# 0077 — A native `_sqlite3` over the system libsqlite3

## Context

x2 had no `_sqlite3`, so `import sqlite3` failed. That broke the stdlib `sqlite3` package,
`dbm.sqlite3` and every library that stores data in SQLite. One of those is IPython, whose
`HistoryManager` keeps cell history in an SQLite database: without it, IPython falls back to an
in-memory dummy history, and `%history -g`, `%rerun` and history across sessions do not work.

CPython builds `Modules/_sqlite` (about 6,000 lines of C over nine files) against SQLite's C
API. The options were:

1. Reimplementing SQLite (its SQL compiler, B-tree, pager and file format) in Rust. That is
   far out of scope, and the result would not match the real engine's behavior.
2. Linking the system library, as `_ctypes` links libffi (ADR 0048) and `_bz2`/`_lzma` link
   libbzip2 and liblzma (ADR 0049). The macOS SDK ships `libsqlite3.tbd` and `sqlite3.h`, and
   the library is in the dyld shared cache of every macOS release x2 supports. Linux
   distributions ship it as `libsqlite3`.

## Decision

- `_sqlite3` (`stdlib/sqlite3/`) calls SQLite through hand-written `extern "C"` declarations
  (`ffi.rs`, `#[link(name = "sqlite3")]`) that follow `sqlite3.h`. Every function used exists
  in SQLite 3.25 and later. CPython requires 3.15.2 at minimum, and the module checks that
  version at import time as CPython does.
- The module is a file-by-file port of CPython 3.15.2's `Modules/_sqlite`. `module.c`,
  `connection.c`, `cursor.c`, `statement.c`, `row.c`, `blob.c`, `microprotocols.c`,
  `prepare_protocol.c` and `util.c` each become one Rust file. They make the same SQLite calls
  in the same order and keep the same exception hierarchy, error-code mapping
  (`sqlite_errorcode`/`sqlite_errorname`), messages, docstrings (copied from the clinic
  headers) and constant tables.
- Callbacks into Python: user functions, aggregates, window functions, collations, and the
  authorizer, progress and trace callbacks.
  - **Finding the runtime.** SQLite runs them from inside `sqlite3_prepare_v2`, `sqlite3_step`,
    `sqlite3_exec`, `sqlite3_blob_*` and `sqlite3_backup_step`. Every such call goes through
    `ctypes::with_current`, which publishes the runtime; the C entry points pick it up again
    with `ctypes::current_rt`. This is the same mechanism ctypes thunks use (ADR 0048).
  - **Failures.** A callback's failure is reported as unraisable
    (`Exception ignored on sqlite3 callback …`) when `enable_callback_tracebacks(True)`, and
    cleared otherwise, as in CPython.
  - **Context ownership.** Each callback context is an `Rc<Callback>`. SQLite owns one
    reference to each function, aggregate and collation context and releases it through the
    destructor callback. The connection holds another in a registry, and the connection's
    `trace` reports the callables from it to the collector. The trace, progress and authorizer
    contexts are owned only by the connection field that holds them. A callback that runs takes
    its own reference first, so replacing the callback from inside it cannot free the context
    while it is in use.
- Aggregate instances: CPython stores the instance's `PyObject *` in SQLite's aggregate context
  memory, where x2's collector cannot see it. x2 writes a nonzero marker word there instead
  and keeps the instance in a per-function dict keyed by the context's address. The dict is
  traced through the connection. `xFinal` removes the instance.
- A prepared `sqlite3_stmt` is owned through an `Rc`, finalized when its last owner drops it.
  The `Statement` object holds one reference. A cursor holds another for the statement it is
  executing or fetching, so collecting the cursor resets that statement and releases its table
  locks (CPython's `cursor_clear`), whatever order the two objects are swept in. Connections
  close with `sqlite3_close_v2`, which keeps the database open as a "zombie" until its last
  statement and BLOB are released, so collection order does not matter. A connection that is
  never closed explicitly gets CPython's `__del__`: `ResourceWarning: unclosed database in …`,
  then it is closed.
- Buffer arguments (parameters, function results, `deserialize`, BLOB writes) are taken with
  `PyBUF_SIMPLE`, so a strided buffer raises `BufferError`, as in CPython.
- Threads are out of scope for x2. `check_same_thread` is accepted and validated, and the
  same-thread check always passes.

## Consequences

- `sqlite3` and IPython's SQLite history work. Query results, error classes and messages match
  CPython wherever both run the same SQLite version.
- Several values come from the library version and its compile options, and differ from
  CPython's bundled SQLite:
  - `sqlite_version`, and the error messages that changed between SQLite versions;
  - `threadsafety` (the macOS library is built with `SQLITE_THREADSAFE=2`, so it is 1, not 3);
  - the default limits (for example `SQLITE_LIMIT_FUNCTION_ARG` 127 instead of 1000);
  - `SQLITE_KEYWORDS`.

  Tests compare behavior, not these values.
- `Connection`, `Cursor` and `PrepareProtocol` list `__new__` in their namespace: a native x2
  type allocates its payload in `__new__`. CPython's types inherit `object.__new__`.
- A statement whose `sqlite3_finalize` fails while it is being collected is not reported as
  unraisable, because no Python may run during the sweep. CPython reports
  `Exception ignored in stmt_dealloc()`.
- History across IPython sessions does not work. IPython 9.18 saves history through a
  `HistorySavingThread`; when the thread cannot start, it falls back to an in-memory SQLite
  database. History within one session (`%history`, `%rerun`) works over that database.
- The `ThreadTests` of `test_sqlite3` fail because they start threads.
  `docs/sqlite3-status.md` has the per-module comparison with CPython.
- Building x2 needs libsqlite3: present on macOS, the `libsqlite3-dev` package on Linux.
