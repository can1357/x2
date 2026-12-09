# 0012 — Scope of the `sys` module

> **Superseded in part by [ADR 0047](0047-sys-without-reference-counts.md):** `getrefcount`, `getallocatedblocks` and the `dlopen` flag functions, listed here as absent, now exist; ADR 0047 records what the memory-manager ones return without reference counts (`remote_exec` stays absent).

## Context

`sys` exposes interpreter internals. Some of them describe CPython's implementation
(reference counts, allocator blocks), some hook its evaluation loop (tracing, profiling,
`sys.monitoring`), and some report sizes that only make sense for CPython's object layouts.

## Decision

- `sys.implementation.name` is `'x2'` (`cache_tag` `'x2-314'`).
- `sys.version_info` and `sys.version` describe the language version (3.14).
- These are omitted, so `hasattr` is false:
  - `getrefcount`;
  - `getallocatedblocks`;
  - `remote_exec`;
  - `getdlopenflags` and `setdlopenflags` (there is no CPython C-extension ABI loader).
- `settrace`, `setprofile`, `gettrace`, `getprofile`, `call_tracing`, `_settraceallthreads`,
  `_setprofileallthreads` and `monitoring` exist (amended by ADR 0027): they run on one event
  layer reached through a stepping dispatch table (`docs/contracts/vm.md` D6). The all-thread setters act on
  the only mutator thread.
- `sys.getsizeof` calls `__sizeof__` as CPython does; the builtin implementations report this
  runtime's real allocation sizes, not CPython's struct sizes.

## Evidence

Standard-library and third-party code feature-tests these names with `hasattr`/`getattr`
before using them. When a name is absent they take their supported fallback; a stub would send
them down the wrong path.

## Consequences

- Debuggers, profilers and coverage tools run on the tracing layer (ADR 0027 lists what
  still differs from CPython).
- `getsizeof` numbers differ from CPython's. Tests that compare them are not admitted.
- Speed and JIT: no per-instruction tracing check exists; activation swaps the dispatch
  table and aborts any trace recording.

## Alternatives rejected

- No-op `settrace`/`getrefcount` stubs: silent wrong answers for code that feature-tests.
- Reporting CPython's sizes in `getsizeof`: invented numbers that describe no real
  memory.

## Follow-up: runtime warnings and audit hooks

Warnings raised by `objects::Rt` and by the VM use the same per-interpreter warning
state as `_warnings` and the unchanged `warnings.py`/`_py_warnings.py`. Both runtime
hooks forward to `builtins::stdlib::warnings::warn`. Stack level 1 is the published
Python frame that triggered the operation; the Rust forwarding call adds no Python
frame and does not adjust that level. Filters may ignore, display, record, or raise
the warning. A raised warning remains pending on the runtime and propagates normally.

Native finalizers in the builtins crate use
`stdlib::warnings::warn_with_source(vm, category, message, stacklevel, source)` when
they need the Python `warn(..., source=obj)` behavior. It retains the object in
`WarningMessage.source`. The VM's separate `SourcedWarningHook`, installed with
`VmThread::set_sourced_warning_hook`, forwards `VmThread::warn_with_source` to the
same function so coroutine and async-generator warnings retain their source objects.
The source-free VM/Rt hooks still delegate with `source=None`. With tracemalloc
unavailable, the unchanged Python formatter omits the allocation hint
line. Error filters return a pending exception to the caller, which owns reporting
it through `sys.unraisablehook` with an appropriate finalization context/message.

`-b`/`-bb` configure the objects runtime's bytes-warning level and the startup
`sys.flags.bytes_warning` snapshot. `-W FILTER`, `-WFILTER`, and `PYTHONWARNINGS`
populate `sys.warnoptions`; the unchanged Python option processor applies them before
the user program. As in CPython 3.14, the synthesized `default::BytesWarning` (`-b`)
or `error::BytesWarning` (`-bb`) option is appended last and takes precedence over
other startup filters for that category. Thus `-b -Werror` still displays a bytes
warning, while `-bb` raises it. Other deprecations, including bool inversion and an
`__index__` result of type bool, obey `-Werror`.

Audit hooks are real per-interpreter Python callbacks registered by `sys.addaudithook`.
The VM's Rust audit hook forwards directly to `builtins::sys::audit`; it never looks
up the mutable Python `sys.audit` attribute and does not duplicate the callback list.
With no callbacks, dispatch performs no Python allocation. Rejection is propagated
before the audited effect, except for the documented CPython handling of audit
errors while reporting uncaught or unraisable exceptions.

The implemented event surface is:

| Event | Payload and emission point |
|---|---|
| `compile` | `(source, filename)` before parsing/decoding: UTF-8 bytes for Python str input, original byte contents for bytes input, `(AST, None)` for an AST object, and `(None, filename)` for direct script-file compilation. Embedded NUL is rejected before this event. Decoding/getting source without compiling does not emit it. |
| `exec` | `(code,)` before explicit `exec`/`eval` execution, imported module bodies, and the direct `__main__` body. Ordinary Python function/class-body calls are not reported as `exec`. |
| `builtins.input` | `(original_prompt_or_None,)`, after validating the standard streams but before flushing, converting the prompt, or reading. |
| `builtins.input/result` | `(result,)` after successful terminal input only. CPython's pipe/replaced-stream fallback does not emit this event. |
| `builtins.breakpoint` | `(resolved_breakpointhook,)` before calling the hook; no event when the hook is missing. Calling `sys.breakpointhook` directly does not emit this builtin event. |
| `builtins.id` | `(computed_id,)` before returning it. |
| `sys.addaudithook` | `()` to existing callbacks before adding the new callback. An `Exception` from an existing hook suppresses registration; a `BaseException` outside `Exception` propagates. |
| `sys.excepthook` | `(hook_or_None, type, value, traceback)` before uncaught-exception reporting. An audit `RuntimeError` suppresses the report; another error is reported as unraisable and the original report continues. |
| `sys.unraisablehook` | `(hook, unraisable_args)` before dispatch, including the default hook. An audit error replaces that report with the default reporting of the audit error. |
| `sys._getframe` | `(frame,)` before returning the frame. |
| `sys._getframemodulename` | `(depth,)` before the lookup. |
| `sys.set_asyncgen_hook_finalizer`, `sys.set_asyncgen_hook_firstiter` | `()` before changing the corresponding hook, with CPython's finalizer-first order and rollback behavior. |
| `open` | `(path_or_fd, mode_or_None, flags)`, including `O_CLOEXEC`, before opening or invoking a custom opener. `_io` factories do not duplicate the underlying `FileIO` event. |
| `import` | `(absolute_name, None, sys.path, sys.meta_path, sys.path_hooks)` before native import lookup when its interpreter cache is missing or `None`; cached non-None entries emit nothing. Dotted parents and from-list children are separate lookups. The path/hook list objects are passed without copying. |
| `os.chdir`, `os.mkdir`, `os.rmdir`, `os.remove`, `os.rename`, `os.chmod`, `os.utime`, `os.link`, `os.symlink` | CPython's converted path/fd, mode/time and directory-fd tuples before the filesystem operation; the absent-directory-fd audit sentinel is `-1`. |
| `os.listdir`, `os.scandir`, `os.truncate`, `os.kill` | CPython's path/fd/length or pid/signal tuple before the effect; omitted enumeration paths are `None`. |
| `os.fork`, `os.forkpty` | `()` before at-fork callbacks. |
| `os.exec`, `os.posix_spawn` | Path and original argv/environment objects before execution/spawning; both spawn variants use `os.posix_spawn`. |
| `os.putenv`, `os.unsetenv` | Encoded name/value byte strings before changing the environment. |

This is not a claim that every CPython audit event is implemented. In particular:

- `sys._current_frames` and `sys._current_exceptions` are not exposed, so their
  events do not exist. Tracing, monitoring, remote-evaluation, and C-extension-loader
  events await those facilities.
- Pure-Python `importlib.import_module` follows its bootstrap implementation and
  does not synthesize the native `import` event. Dynamic-extension filename events
  belong to a future compatible extension loader.
- Sensitive object-attribute access/mutation, direct function/code construction,
  marshal/pickle payload operations, and other native subsystems outside the event
  surface above are not covered by this follow-up.
- There are no invented audit events for POSIX `read`, `write`, `close`, `stat`,
  `access`, `readlink`, or `getcwd`; CPython does not audit those calls.
