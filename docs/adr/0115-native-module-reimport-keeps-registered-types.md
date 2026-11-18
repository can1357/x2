# 0115 — A native module imported again keeps its registered types

## Context

`del sys.modules['_thread']; import _thread` ran the native initializer again. Every type it
registered under a `TypeKey` replaced the earlier one in the interpreter's type registry, and
the natives recognise their objects by registered type (`_thread`'s `reentrant` test is
`is_subtype(type_of(lock), registered(RLOCK_TYPE))`; itertools, `_io`, `_collections`,
`_functools`, … do the same). Objects made before the re-import silently changed kind: every
`RLock` held by `logging` or `threading` became a plain lock, and `logging.shutdown` at exit
deadlocked on its handler lock (`target/scratch/RecAsync/aio/reimp.py`, which deletes every
module `import asyncio` added and imports it again).

CPython's multi-phase modules give a fresh module object with fresh module state; their heap
types are new too, and each object finds its module state through its own type, so old
objects keep working beside new ones. A few types are static and shared (`_weakref.ref`,
`_contextvars.ContextVar`, `_datetime.date`). Interpreter-wide settings live in the
interpreter, not the module: `_thread.stack_size`, `gc` thresholds, `gc.garbage`,
`gc.callbacks`, `atexit` callbacks, `warnings` filters survive a re-import.

## Decision

- `VmThread::init_native` runs a native initializer. The first run in an interpreter registers
  normally. A later run makes the fresh module object with fresh module state, but while it
  runs `register_type` keeps an already registered type under the same key; afterwards every
  value of the new module's namespace that is a superseded new type is replaced by the kept
  one. The rule sits in the registry, so all native modules get it without per-module code;
  subinterpreters have their own registries and are unaffected.
- Interpreter-wide settings are kept where the initializer reset them: `_thread` keeps
  `stack_size`, `gc` shares its state (thresholds, `garbage`, `callbacks`) with the first
  module; `atexit`, `warnings`, `_contextvars`, `signal` and `_imp` already guarded theirs.

## Consequences

- Deviation: after a re-import, `type(old) is new_module.T` is true for registered types where
  CPython gives a distinct heap type (`isinstance(old_rlock, new_thread.RLock)` is `True`, and
  equality between an old and a new `deque` compares contents instead of returning
  `NotImplemented`). Types an initializer creates without a `TypeKey` are fresh, as in CPython.
- An object of a superseded type created during the repeated initialization and stored outside
  the module namespace would not be recognised by the natives; no initializer does this today.
- Tests: `corpus/t6/importlib_mod/reimport_natives_{a,b,c}.py`,
  `corpus/t6/threading_mod/threads_reimport.py`, `crates/builtins/tests/stdlib_thread.rs`
  `native_modules_imported_again_keep_their_types_and_interpreter_settings`.
