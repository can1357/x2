# 0111 — `_asyncio` in Rust, not CPython's `_asynciomodule.c` (supersedes part of 0087)

## Context

ADR 0087 left `_asyncio` unbuilt: `asyncio` ran its pure-Python `Future`/`Task` and
`threading.local` running loop. Two routes existed.

**CPython's C file through the C API** needs, besides the public API:
`_PyThreadStateImpl` with `asyncio_running_loop`, `asyncio_running_task` and the intrusive
`asyncio_tasks_head` list (read through `_PyThreadState_GET()` on every step), the
interpreter's `asyncio_tasks_head`, `_Py_FOR_EACH_TSTATE_BEGIN` over all thread states under
`_PyEval_StopTheWorld` (for `all_tasks` and `current_task(loop)`), `_PyContext_Enter/Exit` on a
thread state, `_Py_ID(...)` (the runtime's static strings), the `futureiters` freelist,
`_PyGen_SetStopIterationValue`/`_PyGen_FetchStopIterationValue`, `_Py_TryIncref`,
`_PyObject_SetMaybeWeakref`, critical sections and the `Py_AsyncioModuleDebugOffsets` section
for remote debuggers. x2 could fake the thread-state struct and the static strings in shim
headers, but not honestly the stop-the-world walk over CPython thread states. Measured cost of
C objects on x2 (instructions retired, x2-w11; `xml.etree` used as the stand-in because a
Future, like an `Element`, is created, mutated, read and passed back into C at high rate):
create + `set` + `get` + `append` ×200k — oracle C 1249 M, oracle pure 2361 M, x2 with the C
module 8288 M, x2 pure 2539 M. A C `Future`/`Task` on x2 would be ~3× slower than the pure
Python ones (every await and step creates and crosses C objects).

**A Rust module over x2 objects** has no such cost.

## Decision

`_asyncio` is `crates/builtins/src/stdlib/asyncio.rs`, a port of `_asynciomodule.c` (3.15.2):
`Future`, `Task` (subclassable, `__dict__`, weak references), `FutureIter`,
`TaskStepMethWrapper`, and `get_running_loop`, `_get_running_loop`, `_set_running_loop`,
`get_event_loop`, `current_task`, `all_tasks`, `_register_task`, `_register_eager_task`,
`_unregister_task`, `_unregister_eager_task`, `_enter_task`, `_leave_task`,
`_swap_current_task`, `future_add_to_awaited_by`, `future_discard_from_awaited_by`, with the C
messages and semantics (eager start, `awaited_by`, cancellation counts, the finalizer reports).

- The C struct members are `Instance` fields (`UNBOUND` = `NULL`), the bit fields and state two
  small ints: Python subclasses append fields and the collector traces everything.
- The running loop and running task are per-thread native-module state
  (`asyncio.running_loop`, `asyncio.running_task` in `vm::registry::PER_THREAD`);
  `current_task(loop)` for a loop running on another thread reads that thread's state
  (`VmThread::thread_state_where`), as CPython walks thread states.
- Native tasks are found by `all_tasks` through a per-interpreter `{token: weakref(task)}`
  dict: the C intrusive lists hold no references, so a pending task nobody references is still
  collected and reported ("Task was destroyed but it is pending!"). Entries of dead tasks are
  pruned when the dict reaches a power of two of at least 64. Third-party tasks use the same
  `WeakSet`/`set` as CPython.
- The C finalizers are `__del__` methods (`tp_finalize`'s slot wrapper on CPython). Instances
  are registered at allocation; `refresh_finalizer` withdraws them
  (`objects::finalize::withdraw_native_finalizer`) whenever the finalizer has no work (no
  unretrieved exception, and for a Task not pending or not logging) and registers them again
  when it has, so a dead Future or done Task is freed by the first collection that finds it.

## Consequences

Instructions retired on x2-w15 (`X2_CODE_CACHE=0`, min of 3; oracle C / oracle pure / x2
pure / x2 native, M): gather of 5×10k trivial coroutines 1910 / 3564 / 7519 / 4772 (−37% vs
pure), queue ping-pong 50k 5352 / 7504 / 11200 / 8148 (−27%), `sleep(0)` loops 200k 4603 / 5102 /
8124 / 7310 (−10%). Peak RSS of the gather kernel 147 MB → 83 MB (oracle 40 MB): every
`Future` and `Task` has a finalizer, so x2 keeps each dead one through one more collection
(CPython frees it at refcount zero); conditional finalizer registration would need the
collector's support. `test_futures` runs all 189 tests (125 were skipped as C-only before);
`test_tasks` (without the thread-hanging `RunCoroutineThreadsafeTests`) runs its C variants
too (1127 run; the failures left are x2's `__context__` after `await`, shared with the pure
classes, and a thread-state teardown test); the basic `test_events` classes run 46 tests as on
the oracle.
