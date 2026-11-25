# 0113 — C API per interpreter: one binding per interpreter, one C API lock

## Context

ADR 0089 §5 kept the C API on the main interpreter: `capi::init` refused subinterpreters and
`_imp.create_dynamic` raised `ImportError: module X does not support loading in
subinterpreters` for every extension, also for multi-phase modules that CPython loads in
isolated interpreters (`_zoneinfo`, `_decimal`, `_elementtree`, `_ssl`, `_sqlite3`, `_ctypes`).

The C API is process-global in three ways: (1) the binding globals every exported function
reads (`RT`, `STATE`, `BOUND_VM` in `lib.rs`, `RUNTIME`/`POLL` and the thread-state TLS in
`runtime.rs`, the `GilShared` registries); (2) statically allocated C memory whose contents
belong to one interpreter: the exported static builtin types (`PyLong_Type`, … with `tp_cache`,
`tp_dict`, `tp_mro`, `tp_bases`, the record in `tp_subclasses`, suite pointers), the statics
other areas adopt (`PyCapsule_Type`, `PyContext*_Type`, struct sequences), extension static
types readied by `PyType_Ready`, the `PyExc_*` pointers (mirrors of the interpreter's exception
classes) and the `datetime` C API table; (3) the extensions' own C globals. CPython makes (1)
and (2) per interpreter (static builtin types keep per-interpreter state since 3.12) and relies
on each extension declaring `Py_mod_multiple_interpreters` for (3). x2 cannot give the static
objects per-interpreter fields: their layout is CPython's ABI and C reads the fields directly.
Every interpreter has its own heap (ADR 0089), so no x2 object may be reachable from two
interpreters.

## Decision

1. **One binding per interpreter.** `capi::init(vm)` binds any interpreter: it creates a
   `binding::Binding` holding the interpreter's `CapiState`, the runtime area's `RuntimeState`
   and `PyInterpreterState`, the `GilShared` values and its copies of the interpreter-bound
   static memory. An interpreter that never loads an extension has no binding and pays nothing
   (per-subinterpreter memory and start-up unchanged).
2. **One C API lock.** Once a second interpreter binds, the process has one more GIL, the C API
   lock (a `vm::gil::Gil`); a process that binds one interpreter (every program that never
   imports an extension in a subinterpreter) never makes it, and its GIL takes cost one null
   load more. The second binding makes the lock held by its thread, joins the first binding's
   GIL to it (`Gil::join_from`: it waits for that GIL like any thread, installs the join and
   releases both) and then its own; every later binding joins its own GIL (`Gil::join`): from
   then on every take of a joined GIL also takes the C API lock, and every release releases it
   first. Interpreters that use the C API
   therefore run one at a time, as under one shared GIL; interpreters without extensions keep
   their own GIL and run in parallel. `own_gil=True` (the isolated default) means exactly that:
   the interpreter's Python code has its own GIL until it binds the C API; it is still reported
   by `get_config()` as given. A thread waiting for the C API lock asks the holder to drop it
   through the holder's eval breaker after a switch interval, as for any GIL. Lock order: an
   interpreter's GIL, then the C API lock; a thread never waits for a GIL while it holds the
   C API lock (attaching to another interpreter releases the caller's GIL first), except the
   thread making the lock, which waits for the first binding's GIL: that GIL's threads do not
   take the lock before the join. When that interpreter's GIL finalizes (its teardown hooks,
   the last C code, are done), the wait ends without a join. In a `fork()` child the bound
   GILs join a fresh lock (a vanished thread may hold the old one's mutex).
3. **Switching.** The C API lock remembers the binding whose thread holds it. When a thread of
   another binding takes it, the switch (a) publishes that binding's globals (`RT`, `STATE`,
   `BOUND_VM`, `RUNTIME`, `POLL`, the `GilShared` generation), (b) saves the contents of every
   *region* of interpreter-bound static memory into the previous binding and copies the new
   binding's contents (or the region's pristine contents, for memory the new binding never
   bound) into place, and (c) installs the calling OS thread's thread-state records of the new
   binding. Regions are registered by the code that first writes them (`bind_static`,
   `PyType_Ready` of a static type, `exceptions::init`, `datetime::init`, the first parse with
   an Argument Clinic `_PyArg_Parser`, which caches its keyword tuple) together with their
   pristine bytes. A switch costs one copy of the registered regions (about 100 KiB with the
   builtin types); taking the lock again in the same binding costs nothing.
4. **Static types.** A statically allocated type object is process-wide C memory with
   per-interpreter contents: every interpreter that uses an extension's static type readies it
   itself (`PyType_Ready` sees the pristine, unready contents) and gets its own x2 type; the
   builtin statics are bound to each interpreter's builtin types at binding. Pointer identity of
   static types (`Py_TYPE(o) == &PyLong_Type`, `PyExc_ValueError` used as a value) holds in every
   interpreter. C code running without the GIL must not read the fields of a static type that
   binding or `PyType_Ready` fills (`tp_dict`, `tp_mro`, `tp_bases`, `tp_cache`, `tp_flags`, the
   inherited slots and suites) while other interpreters use the C API: another interpreter's
   contents, or the pristine ones, may be in place. The fields C sets in its own static
   initializer (`tp_name`, `tp_basicsize`, its own slots) are the same in every copy. Extensions that keep objects in C globals
   (single-phase modules) cannot be used from a subinterpreter at all (5).
5. **Loading in a subinterpreter** follows CPython 3.15's `import_run_extension`: the module's
   init function runs with the *main* interpreter active (the calling OS thread attaches to it,
   binding the main interpreter's C API if needed); a single-phase result is then refused in
   the subinterpreter with `ImportError: module X does not support loading in subinterpreters`
   (also when the module is in the single-phase cache, before its init function runs again).
   An exception from the init function is reported as unraisable in the main interpreter
   (`Exception while importing from subinterpreter`) and the subinterpreter gets
   `ImportError: failed to import from subinterpreter due to exception`. A multi-phase
   definition is turned into a module in the subinterpreter after CPython's
   `Py_mod_multiple_interpreters` check: `Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED` is refused
   in every subinterpreter that checks extensions, and a module without
   `Py_MOD_PER_INTERPRETER_GIL_SUPPORTED` in such a subinterpreter with `own_gil`, both with
   the same message (x2 would run them under the C API lock, but the result follows CPython).
   Whether a subinterpreter checks extensions is its `check_multi_interp_extensions` unless
   `_imp._override_multi_interp_extensions_check` set an override in it (-1 never, 1 always,
   0 back to the configuration; it returns the previous value and raises `RuntimeError` in the
   main interpreter), as in CPython; x2's own native modules that CPython marks as not
   supporting subinterpreters (or as needing the shared GIL) follow the same check.
   PEP 793 `PyModExport_*` hooks run in the importing interpreter, as in CPython.
6. **Module state and heap types** are per module object, hence per interpreter:
   `PyModule_GetState`, `PyType_FromModuleAndSpec`, `PyType_GetModuleState` need nothing
   beyond (1).
7. **Interpreter end.** When a bound subinterpreter ends (its last teardown hook), every module
   created from a definition that still has C state gets `m_clear` and then `m_free` (CPython's
   `finalize_modules` clears and deallocates the modules), its type records and the binding's
   region copies are freed, the binding leaves the C API lock and the lock's pristine contents
   are put back. The main interpreter's end is unchanged (C objects still referenced by
   extension globals are leaked, as CPython leaks them).
8. **Interpreter and thread states.** `PyInterpreterState` is per binding: `PyInterpreterState_Get`
   and `PyThreadState_GetInterpreter` return the current interpreter's, `PyInterpreterState_GetID`
   its interpreter id (`_interpreters.get_current()[0]`), `PyInterpreterState_GetDict` its own
   dict; `PyInterpreterState_Main`/`Head`/`Next` walk the bound interpreters, main first. A
   thread state belongs to one interpreter: an OS thread that runs C code in two interpreters
   has one record in each. `PyGILState_Ensure` on a thread that holds a GIL addresses the active
   binding, on a thread x2 runs or one with records the binding of its records, and on any
   other thread adopts it into the main interpreter (CPython's `autoInterpreterState`). As in
   CPython, every `_interpreters.exec`/`call` runs on a thread state made for it
   (`interpreters::enter`), so context variables (the `decimal` context) and thread-local data
   do not carry over from one call to the next.
9. **Deviation:** single-phase modules are refused also in legacy subinterpreters
   (`check_multi_interp_extensions=False`), where CPython copies the module's dict from the main
   interpreter: objects cannot be shared between x2 heaps. `Py_NewInterpreter`,
   `Py_NewInterpreterFromConfig` and `Py_EndInterpreter` (embedding C code that switches its own
   thread into a new interpreter) keep returning their error status and fatal error; the
   Python-level API (`concurrent.interpreters`) is the way to create interpreters.

## Consequences

`_zoneinfo`, `_decimal`, `_elementtree`, `_ssl`, `_sqlite3` and third-party multi-phase modules
that support subinterpreters load in subinterpreters; numpy's `_multiarray_umath`
(`Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED`) is refused in checking subinterpreters with
CPython's message, which numpy wraps in its own `ImportError` (in non-checking subinterpreters,
ADR 0205 promotes such extensions' writable static data into per-binding regions and pins the
C API lock while their GIL-released code runs). Interpreters that use the C API do not run in parallel (CPython
runs them in parallel when the modules declare per-interpreter GIL support). Each bound
subinterpreter costs its own builtin-type binding (the static type records, the exception
mirrors) and a copy of the regions. `vm::gil` gains the join; `vm::interpreters` gains entering
the main interpreter from another one for the init function (5).
