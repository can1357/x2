# 0052 — C API: ints and floats get a fresh C object per crossing

## Context

x2 stores floats and ints in −2⁴⁶…2⁴⁶−1 as immediates (`crates/abi/src/value.rs`): they have
no heap object to bind a mirror to.

## Decision

`None`, `True`, `False`, `Ellipsis`, `NotImplemented` and the ints −5…1024 are statically
allocated immortal objects. Every other immediate gets a fresh mirror each time it crosses into C
(`docs/contracts/capi.md` §4.5), so `x is y` on two such values that crossed separately may be
false (legal CPython behaviour for non-cached ints and floats). A mirror whose count reaches zero
is freed when the outermost C call returns, not at once, so `PyList_Append(l, v); Py_DECREF(v);
use(v)` stays valid. C objects are 16-byte aligned, as CPython's.

## Evidence

dquickts documents the same deviation (`README.md` "Known deviations").
