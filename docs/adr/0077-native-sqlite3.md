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

- `_sqlite3` (`stdlib/sqlite3/`) calls SQLite through hand-written C declarations (`ffi.rs`)
  that follow `sqlite3.h`. On native Linux builds where `build.rs` discovers the shared library,
  the first `_sqlite3` import opens it by its run-time name and resolves its symbols once;
  a missing library or symbol raises `ImportError`. Builds without discovery support still
  link SQLite directly, including macOS, where system SQLite lives in the dyld shared cache.
  Every function used exists in SQLite 3.25 and later. CPython requires 3.15.2 at minimum, and
  the module checks that version at import time as CPython does.
- The module is a file-by-file port of CPython 3.15.2's `Modules/_sqlite`. `module.c`,
  `connection.c`, `cursor.c`, `statement.c`, `row.c`, `blob.c`, `microprotocols.c`,
  `prepare_protocol.c` and `util.c` each become one Rust file. They make the same SQLite calls
  in the same order and keep the same exception hierarchy, error-code mapping
  (`sqlite_errorcode`/`sqlite_errorname`), messages, docstrings (copied from the clinic
  headers) and constant tables.
  The extra prepared-statement operations for `bun:sqlite` live in `_x2_sqlite3`,
  not in the CPython-compatible `_sqlite3` namespace. Eager Bun calls reuse a cursor,
  releasing its statement even after a partial read or error; a streaming iterator owns
  its cursor across yields. SQLite's reprepare counter invalidates cached column names
  and the row-object template after automatic schema changes. The bridge reads SQLite
  storage classes into JS values directly (including safe integers and owned blob views),
  without changing DB-API row factories or conversions.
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
  locks (CPython's `cursor_clear`), whatever order the two objects are swept in. The
  connection keeps weak references to its statements and finalizes the live ones when it
  is closed or collected (not when `__init__` runs again: cursors keep reading the old
  database, as in CPython), then closes with `sqlite3_close_v2`: CPython's reference counting has already
  finalized the statements of unreachable cursors by then, so without this the collector's
  timing decided whether the close completed (a WAL checkpointed, locks released; it broke
  `dbm.sqlite3`). A cursor still reachable at close then has no statement; its later use
  raises "Cannot operate on a closed database." as before. BLOBs and backups still defer the
  close (`sqlite3_close_v2`'s "zombie"). A connection that is
  never closed explicitly gets CPython's `__del__`: `ResourceWarning: unclosed database in …`,
  then it is closed.
- Buffer arguments (parameters, function results, `deserialize`, BLOB writes) are taken with
  `PyBUF_SIMPLE`, so a strided buffer raises `BufferError`, as in CPython.
- SQLite calls that can block or run long (`open`, `close`, `prepare`, `step`, `exec`,
  `blob_open`/`read`/`write`, `backup_init`/`step` and the backup's `sqlite3_sleep`) run with
  the GIL released, as CPython's `Py_BEGIN_ALLOW_THREADS` brackets: `with_rt` publishes the
  runtime for the callbacks and calls `release::released`; the closure holds only SQLite
  handles and Rust-owned buffers. Every callback (functions, aggregates, window functions,
  collations, authorizer, progress and trace handlers) takes the GIL back through
  `callback_rt`, which uses the C API's `PyGILState_Ensure`/`Release` when the thread does not
  hold it; registering a callback binds the C API first. Connections open with
  `SQLITE_OPEN_FULLMUTEX`, so a connection shared with `check_same_thread=False` stays safe
  with a library built multi-thread (`SQLITE_THREADSAFE=2`, macOS) rather than serialized.
  `check_same_thread` is enforced at CPython's call sites (`pysqlite_check_thread`).
- A statement that may write (`sqlite3_stmt_readonly` false: DML with `RETURNING`, DDL,
  `PRAGMA`s) and returns rows is stepped to its end at `execute`: its rows are kept on the
  cursor as `sqlite3_value_dup` copies and the statement is reset at once. SQLite makes all
  changes during the first step and buffers `RETURNING` rows itself, so fetching from the
  copies gives the same rows (`text_factory`, converters and `row_factory` still apply at
  fetch; `rowcount` is set when the rows run out, as in CPython). Without this, an unfetched
  `PRAGMA journal_mode = wal` (what `dbm.sqlite3` does) kept a read transaction open until the
  collector reclaimed its cursor, and the connection's autocommit writes did not commit;
  it no longer depends on collection timing. Errors of the later steps raise at `execute`.
- Read-only statements that cursors nobody references left running (a `SELECT` dropped
  half-read) are reset before the connection's next execute, best effort: CPython's
  reference counting resets them when the cursor goes away, and a running statement holds a
  read transaction (an autocommit connection then commits nothing;
  `VACUUM` fails). When more of the connection's statements run than survived the previous
  such check, a young collection reclaims the unreachable cursors, whose sweep resets their
  statements, and a full one follows if that left the count above the survivors' (the
  abandoned cursor was promoted) (`Connection::release_abandoned_statements`). While
  survivors keep running, a full collection is retried after 1, 2, 4, … executions (a stale
  native-stack word can keep a dropped cursor alive through one collection). A cursor that
  stays reachable keeps its statement running, as in CPython; a program that keeps adding
  reachable running cursors pays a full collection per new one.

## Consequences

- `sqlite3` and IPython's SQLite history work. Query results, error classes and messages match
  CPython wherever both run the same SQLite version.
- Several values come from the library version and its compile options, and differ from
  CPython's bundled SQLite:
  - `sqlite_version`, and the error messages that changed between SQLite versions;
  - `threadsafety` (the macOS library is built with `SQLITE_THREADSAFE=2`, so it is 1, not 3);
  - the default limits (for example `SQLITE_LIMIT_FUNCTION_ARG` 127 instead of 1000);
  - `SQLITE_KEYWORDS`.
  - Apple's system library keeps WAL files after a complete close (persistent WAL: the
    `-wal` file truncated to 0 bytes, the `-shm` file kept); CPython's bundled library and
    Linux's delete them.

  Tests compare behavior, not these values.
- `Connection`, `Cursor` and `PrepareProtocol` list `__new__` in their namespace: a native x2
  type allocates its payload in `__new__`. CPython's types inherit `object.__new__`.
- A statement whose `sqlite3_finalize` fails while it is being collected is not reported as
  unraisable, because no Python may run during the sweep. CPython reports
  `Exception ignored in stmt_dealloc()`.
- History across IPython sessions does not work. IPython 9.18 saves history through a
  `HistorySavingThread`; when the thread cannot start, it falls back to an in-memory SQLite
  database. History within one session (`%history`, `%rerun`) works over that database.
  `docs/sqlite3-status.md` has the per-module comparison with CPython.
- Building x2 needs libsqlite3: present on macOS, the `libsqlite3-dev` package on Linux.
