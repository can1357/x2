# 0080 — No typed list storage or typed instance slots

## Context

x2's speed list had "typed storage: lists of ints or floats without boxes, instance slots holding
unboxed floats, so numeric traces load and store machine values" as a speed item, after PyPy's
list strategies and V8/PyPy typed fields. x2's `Value` is NaN-boxed
(`docs/contracts/value.md`): a float is stored as its raw bits, an immediate int is tagged,
`bool` and int subclasses have their own kinds. A list's items and an instance's slots are
already 8-byte machine values with no box behind them, and traces already store floats with
a plain `str d` and no write barrier. The only per-access work typing could remove is the
tag guard and the move into a floating-point register (4 arm64 instructions per load).

## Decision

- **No list strategies** (separate `i64`/`f64` arrays with transitions). They save no memory
  and no allocation here, and every generic consumer (GC tracing, sort, slices, iterators,
  pickling, the C API's pinned `PyList_GET_ITEM` and `_PyX2_ListItems` arrays) would have to
  convert.
- **No per-list element-kind hint for now.** The design that would pay first (a kind byte in
  `List`'s padding, weakened on every store of another kind; traces guard it once per list and
  load `flt` without a per-element guard) is in `docs/design/typed-storage.md` §3 B. It is
  deferred until machine code dominates the numeric kernels; today it gains at most 4 % on
  `bench/nbody.py` and 1–2 % on the others, and every list writer must maintain it.
- **No typed instance slots.** Removing the type guard of a float attribute needs per-slot
  kinds in the shared keys plus trace invalidation; `bench/float_ops.py` would gain at most
  2 %. The redundant `UNBOUND` tests and repeated slot-count and bounds checks around slot and
  item loads are removed by typed guarded loads in the recorder and by folds instead
  (`docs/design/typed-storage.md` §4).

## Evidence

`docs/design/typed-storage.md` §1–§2 (release build `x2-1912`, arm64):

- Machine code is 23–40 % of the run time of nbody, spectral_norm, float_ops, fannkuch and
  `bench/micro/list_ops.py` with `--jit=on`; the rest is iterator and tuple allocation,
  generator feeding for `sum(<genexpr>)`, GC marking, a list-reversal helper, and list buffers
  growing past 8 KiB.
- Type guard + `fmov` are 19 % of the loop instructions of nbody's hot traces, one guard per
  element in the other kernels.
- A C model of x2's guard: free in a latency-bound reduction (0.58 vs 0.59 ns/element), 0.1 ns
  per guard in a throughput-bound loop (0.30 vs 0.63 ns/element with three guards). Only a
  synthetic throughput-bound float-list loop (`c[i] = a[i] * b[i] + c[i]`, 1.07 ns/element
  in x2) would gain about 30 %.
