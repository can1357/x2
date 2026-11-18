# Calling C functions from traces (`CALLC`): design note

Status (Nov 18): built as a first step without a new IR op (ADR 0125). A call site whose
callee is a C API definition (`NativeFn::Foreign`: a C function of any calling convention or
a C slot's wrapper) with at most three arguments records as a call of the helper
`TRACE_FOREIGN` (`CALLS` + `guard NE MISSING` + `ERRCHK`, every effect: `ALLOC | RAISE |
PYTHON | STORE | LOAD`, so every heap and version load is re-read after it; `th.pc`/`th.base`
published; record/calls.rs `trace_call`, helpers.rs `trace_foreign`/`foreign_body`), which
re-dispatches from the callee at run time (declining with `MISSING` before any effect when it
is not such a definition or the receiver does not fit) and runs the definition's shared body:
the interpreter's dispatch is gone, the argument handles, `CallScope` and result check stay.
Once the C function ran, the helper returns its result or `Value::ERR` (never `MISSING`).
Profiling: `TRACE_FOREIGN` and `TRACE_NATIVE` decline while a profile or trace function or a
`sys.monitoring` tool is active (`VmThread::tracing_active`), and after each `TRACE_FOREIGN`
the recorder emits `snap_after(next)` + the `TRACING_OFF` helper + a guard, so a Python
callback inside the C call that turns one on makes the trace leave right after the call (its
result stored) and the interpreter reports every later event, as CPython does.
Direct sites (Nov 18, ADR 0125 §6): a call without keywords of a C method definition whose
arity fits its convention records as `TRACE_CDIRECT(site, callee, args…)` instead, with a guard
on the callee's identity and, for a method descriptor, on the receiver's type version; the
site (`objects::descr::ForeignDirect`, made by `capi::cfunction`) fixes the convention and how
`self` is found (a module function's module mirror pinned in it), so the call skips the
re-dispatch, the keyword and arity checks and the module's binding lookup (METH_NOARGS from a
trace 639 → 528 instructions on w60-linux, CPython 351).
Test: `capi/tests/t_trace_foreign.c` under `capi/tools/test.py --mode jit` (method descriptors
of every convention with receivers of two types, a wrong receiver, a module whose class
changes mid-loop). Not done: the frame write-back of `CALLG` (a C function that calls back
into Python reading its caller's locals sees the values the trace last wrote back) and
`KPTR` statics (§2). Measurements: `capi/tools/capibench.py` on the Linux box.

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
