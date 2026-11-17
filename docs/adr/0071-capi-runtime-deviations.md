# 0071 — C API runtime: one interpreter, synthesized code objects, no finalization from C

Status: §1 superseded by [ADR 0089](0089-subinterpreters-one-vmthread-per-interpreter.md) for
the Python-level subinterpreter API (`_interpreters`); the C-level functions of §1 still behave as
written here, and the C API stays bound to the main interpreter.

## Context

The runtime area (W13, `crates/capi/src/{runtime,eval,context,pyos}.rs`) exports CPython
3.15.2's `pystate.h`, `ceval.h`, `pythread.h`, `pylifecycle.h`, `pythonrun.h`, `code.h`,
`frameobject.h`, `context.h`, `pytime.h` and `pyhash.h` families into a process whose
interpreter is already running (x2 loads extensions; it is not embedded). Four CPython
behaviours need state x2 does not have:

1. Subinterpreters and the embedding lifecycle (`Py_NewInterpreter`,
   `PyInterpreterState_New`, `Py_FinalizeEx` followed by a new `Py_Initialize`).
2. Code objects built from CPython bytecode (`PyUnstable_Code_New*` with `co_code`,
   `co_consts`, `co_names`, `co_linetable`, `co_exceptiontable`); x2 runs its own bytecode
   (ADR 0011).
3. ~~Thread states for other OS threads: x2 runs Python on one thread (contract §14, T1).~~
   Superseded by ADR 0088 (OS threads under a GIL) and contract §14.
4. Interactive input from a C `FILE` (`PyRun_InteractiveLoop`, `PyRun_AnyFile` on a tty).

## Decision

1. There is one interpreter state and one main thread state. `Py_NewInterpreter` returns
   NULL, `Py_NewInterpreterFromConfig` an error status, `PyInterpreterState_New` raises
   `RuntimeError`, `Py_EndInterpreter` and `PyInterpreterState_Delete` are fatal.
   `Py_Initialize*` and `Py_PreInitialize*` succeed without doing anything;
   `Py_FinalizeEx` returns 0 without finalizing (the interpreter finalizes itself at exit,
   running `PyUnstable_AtExit` callbacks at its teardown and `Py_AtExit` functions from the
   C `atexit` list). `Py_Exit` runs x2's normal shutdown and exits.
2. `PyCode_NewEmpty` and `PyUnstable_Code_New*` validate their arguments exactly as CPython
   (same exceptions and messages), then build the same stand-in code object as
   `types.CodeType(...)` with empty bytecode (`vm::code::new_stand_in`): a compiled `def` with
   the requested parameter shape and kind, every position on the first line, renamed, whose
   attributes (`co_flags`, `co_varnames`, `co_consts`, `co_freevars`, `co_code`, ...) report
   the given fields and whose body raises `SystemError` when run. The given bytecode is never
   executed. `PyFrame_New` makes a frame object that is not on the stack, at instruction 0
   (`f_lasti` 0, CPython 2).
3. *Superseded (ADR 0088, `docs/design/threads.md` §12, contract §14): every OS thread has
   its own thread state, `PyEval_SaveThread` releases the GIL, `PyGILState_Ensure` adopts
   foreign threads and `PyThread_start_new_thread` starts threads. The text below records the
   original single-thread decision.* The GIL functions are single-thread implementations:
   "holding the GIL" is the main thread state being current. `PyGILState_Ensure` from another thread is fatal;
   `PyThread_start_new_thread` returns `PYTHREAD_INVALID_THREAD_ID` as x2's
   `_thread.start_new_thread` fails. Locks, TSS keys and `Py_AddPendingCall` work from any
   thread; pending calls run at the interpreter's next C API service point. The
   `PyCriticalSection*` functions are no-ops, as in CPython's default build.
4. `PyRun_AnyFile*` always reads the stream to its end and runs it as a file;
   `PyRun_Interactive*` and `Py_RunMain` are not exported. `Py_Main` and `Py_BytesMain`
   (stable ABI) are exported as fatal errors, so stable-ABI binaries that reference them load
   (ADR 0078).

## Consequences

Extensions that create code objects for tracebacks (Cython, pybind11, numpy) get named code
and frame objects with the right file and line. Extensions that execute code objects they
built from CPython bytecode, embed a second interpreter, or call into Python from their own threads do not
work and fail loudly (an exception or a fatal error), never silently.
