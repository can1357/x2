# Calling C functions from traces (`CALLC`): design note

Status: design only (Nov 18). Measurements: `capi/tools/capibench.py` on the Linux box.

## 1. What a C call costs today

A trace reaches a C extension function only through `CALLG` (jit-ir.md §5.5): the backend
writes every snapshot slot back, publishes `th.pc`/`th.base`, and the stepping helper executes
the `CALL*` bytecode in the interpreter (`CALL_NATIVE` → `native_cached` → `call_def` →
`capi::cfunction::call_c_method`). That is why `--jit=on` and `--jit=off` cost the same per C
call in the capibench table (METH_NOARGS ≈ 830 instructions on both, CPython 351). Of a
METH_NOARGS call on `w28-linux` (LBR profile):

| part | share |
|---|---|
| interpreter dispatch of the call (`CALL_NATIVE`, `native_cached`, `call_def`) | ~20% |
| handle of `self` (`mirror::try_new_ref`: bindings lookup, `refresh`) | ~10% |
| `CallScope` enter/exit (runtime publication, per-thread depth, drain, service) | ~15% |
| result check (`check_result`), argument vector (`CArgs`) | ~8% |
| the C function itself | < 2% |

## 2. `CALLC`

A guarded, direct call of one C function definition, recorded at a `CALL`/`CALL_METHOD` site
whose callee is a builtin made by `PyCFunction_New*` / a method descriptor of a C type, with
calling convention `METH_FASTCALL`, `METH_O` or `METH_NOARGS` (no keywords at the site).

Recording:
- Guard the callee by identity (`KPTR` of the builtin or descriptor) and its `ml_meth`/flags are
  then constants of the trace. A bound `self` that is a trace constant (a module function's
  module) gets a *pinned handle*: the trace takes one C reference on the module's mirror when
  it is compiled and releases it when the trace is flushed (under the GIL), and roots the module
  in the trace's constant root range, so the handle is a `KPTR` with no lookup at run time.
- Statics (None, booleans, ints −5…1024) are passed as `KPTR` of the static object.
- Other arguments are `Val`s; their handles are made inside the helper.

IR: `CALLC callinfo, CARG…` with effects `ALLOC | RAISE | PYTHON | STORE` (C code may run
Python, release the GIL, collect, raise), followed by `ERRCHK`. One helper per convention,
`x2_capi_callc_{noargs,o,fast}(th, meth, self_op, args…, nargs)`: enter the `CallScope`, make
the argument handles, call `meth`, `check_result`, leave the scope (drain, service), return the
result `Value` or `MISSING` with the exception pending.

## 3. What must hold

**Frame state (as for `CALLG`).** C code can call back into Python, inspect frames
(`sys._getframe`, tracebacks, `PyEval_GetFrame`), release the GIL so other threads run and
collect, or raise. So before the call the backend writes back every snapshot value slot
without `NORESTORE` and publishes `th.pc` = the `CALL` instruction (inside inlined frames: the
enclosing call's pc) and `th.base`; after it, every slot read re-`SLOAD`s and the recorder emits
the `th.pc`/`th.base` guards on a `SNAP_SYNC` snapshot exactly as after `CALLG`. The published-pc
rule (TODO.md) and jit.md §10.4 apply unchanged: nothing allocates between the write-back and
the call.

**Collector.** The helper is a GC point (`ALLOC`): references the trace keeps across it live in
callee-saved registers or spill slots (jit-ir.md §6.2, native-stack roots); the argument
`Value`s are also held by the frame slots just written back, so the handles the helper makes
cannot lose their x2 objects. Pinned handles are counted references (`ob_refcnt`) plus a root
of the module in the trace's root range; a trace flush (always under the GIL of the trace's
interpreter) releases both. No deferred store (`opt::defer`, jit-ir.md §5.10) may be pending at
a `CALLC`: the defer pass treats it as a barrier, like `CALLS`. `--gc-stress` with the C suite
is the test.

**Exceptions.** On `MISSING` the `ERRCHK` exit leaves through the `CALL`'s snapshot with the
exception pending and the interpreter unwinds from the published pc, so the traceback line,
`sys.exc_info()` and `except` handlers in the trace's own frame are those of the interpreted
call. A C function that returns a result with an exception set, or NULL without one, is turned
into `SystemError` inside the helper (`check_result`), as now.

**Interpreter state the call may change.** `PYTHON`/`STORE` effects: the optimiser forwards no
load across `CALLC` (heap fields, dict versions, globals) and re-checks the guards that
depend on them, as for `CALLS`. Monitoring: a trace with `CALLC` carries the monitoring-version
guard, so `sys.setprofile`/`sys.monitoring` C-call events (`c_call`/`c_return`) exit to the
interpreter that emits them.

**Determinism** (jit.md §10.5): whether a site records as `CALLC` depends only on the callee
object and its flags.

**Subinterpreters (ADR 0113).** Traces are per interpreter; the pinned handle is a mirror of the
trace's interpreter's binding, which is the active one whenever that interpreter's thread runs
the trace (holding its GIL holds the C API lock).

## 4. Expected effect

The dispatch share and the `self` handle disappear (≈ 30% of a METH_NOARGS call), and a static
or pinned argument costs nothing; the `CallScope`, `check_result` and per-argument handle costs
stay. Gains beyond that come from the C API itself (§1 rows 2–4), which `CALLC` shares with the
interpreter: cheaper `CallScope` and handle lookups help both.
