# 0119 — C API: mirrors of a C call's temporaries are freed when the call returns

## Context

A bound mirror (`docs/contracts/capi.md` §4) lives until its x2 object dies: the weak sweep
of the next collection orphans it and the C API service frees it. For the argument tuple and
keyword dict a trampoline makes for one C call this costs a `bindings` insert, a sweep visit
and a queued release per call: capibench on w30-linux measured `METH_VARARGS` at 3498
instructions against CPython's 686.

## Decision

`mirror::release_temporary` frees the mirror of the argument tuple and keyword dict a
trampoline made (`METH_VARARGS`, `tp_new`, the `tp_call`/`tp_init` slot wrappers; never the
shared empty tuple) when the call returns and C holds no reference: CPython's timing for a
call's argument tuple, no deviation.

An earlier version also freed tuples, floats, ints and complex numbers C hands to x2 as soon
as x2 copied them, and immediates at count zero when x2 had not read them; both are
withdrawn: `_decimal`'s `Context(Emin=-9)` kept a borrowed pointer to a keyword value whose
mirror getargs had made and released (`corpus/t6/decimal_mod/c_accelerator.py` aborted).

## Evidence

capibench (`capi/tools/capibench.py`) `METH_VARARGS` 3498 → 2963 instructions on w31-linux;
C suite in plain, `--gc-stress` and `--gc-verify`; numpy gate on x2-w31 (137/137).
