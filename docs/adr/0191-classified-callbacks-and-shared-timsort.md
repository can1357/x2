# 0191 — Builtin callbacks classified once; JS sort on the shared timsort

## Context

The JS array builtins that take a callback looked at it again for every element.
`Array.prototype.sort` ran a non-adaptive bottom-up merge sort over indices and, per
comparison, re-validated the comparator's bytecode (`binary_callback`: type, flags, the
canonical instruction words, three out-of-line `Op::from_u8` calls) before computing
`a - b`, then called `js_to_number` out of line: 8.8 ns per comparison against node's
6.2 ns with a full JS call. A general comparator went through `call_this` →
`objects::call::call` → the call hook → `call_python` (27 ns per comparison against 7 ns),
after first failing the same pattern check. Sorted input still cost `n log n / 2`
comparisons (85 ms against node's 17 ms for 150 sorts of 10 000 sorted numbers).

Python's `list.sort` already had a port of CPython's timsort (powersort merging,
galloping, robust to inconsistent comparisons), but it compared with Python `<` only.

Every nested call from Rust also paid avoidable fixed costs on the native side:
`dispatch::execute` had two `run_match` instantiations (the recording ones) inlined, which
gave it a 2 KiB stack frame and saves of every callee-saved register, general and floating
point; `frame::leave`, which returns from every `ENTRY` frame, was a cold function with the
generator and continuation returns inlined into it; `frame::push_entry` copied the
arguments with a `memmove` call.

## Decision

- `objects::list::timsort_by(rt, keys, values, order)` exposes the timsort over private,
  hole-free lists with any strict order (`trait SortLess`). `list.sort` uses it with
  Python's order; JS `sort`/`toSorted` collect the present non-`undefined` elements (counting
  `undefined`, which the spec never compares and sorts last) and sort them with it: by the
  comparator's sign, or by string keys converted once for primitives (objects still convert
  at each comparison). JS uses `SortLess::CLASSIC`: the run detection, single minimum run
  length and `merge_collapse` policy of CPython's original listsort, which V8's
  `Array.prototype.sort` ports, instead of the current listsort's equal-tolerant descending
  runs, per-run minimum lengths and powersort. With `NaN` read as `+0` every V8 decision is
  `order < 0`, so even an inconsistent comparator (one answering `NaN`, `(a, b) => a < b`)
  gets node's permutation; the current listsort's policy gave
  `["10", "9", "1", "x"].sort((a, b) => a - b)` as `1, x, 9, 10` where node gives
  `1, 9, 10, x`. Typed-array sorts keep their merge sort.
- `js_runtime::callback::Callback` classifies a callback once per builtin call: a body
  `return x OP y` over its two explicit parameters runs inline while the operation needs no
  user code (and no tracing function is active); for a comparator `a - b`/`b - a` the sort
  compares numbers directly, and when every value is a number other than NaN it sorts them
  with a native stable sort (the same permutation, no visible calls). A callback with an
  `undefined` receiver is called through `vm::call::RepeatedJsCall`, which reuses one
  validated `ENTRY` frame window (`frame::EntryFrame`) across the builtin's calls; a
  `thisArg` goes through `call_this` as before. Users: `sort`, `toSorted`, `reduce`,
  `reduceRight`, `map`, `filter`, `forEach`, `find*`, `some`, `every`, `flatMap`, and the
  typed-array `sort`, `every`/`some`/`find*`/`forEach`, `filter`, `map`,
  `reduce`/`reduceRight`. (`RepeatedJsCall`, `EntryFrame` and the native numeric sort came
  from a9ec425a, which applied them to `sort` and `reduce` only; this change replaced that
  commit's per-comparison pattern check and merge sort and widened the frame reuse.)
- `run_match` is never inlined, `leave` returns `ENTRY` and `PY` frames without a stack frame
  (the generator and continuation returns moved to a cold `leave_slow`), `push_entry` stores
  up to four arguments directly, and the timsort's one-item moves skip `memmove`.

Not done: sharing one `NativeFloor` snapshot across a builtin's calls (the floor contract,
gc.md and vm.md §13, wants it taken by the nested-run function itself, and the JIT recorder
keys nested drivers on its address), and entering a callback's entry trace directly from
native code, which would skip only the `ENTER` dispatch: the trace still leaves at `RETURN`
through a fast exit, so that gain needs entry traces that return from `ENTRY` frames
themselves (jit engine).

## Evidence

Profiles (JsonSort slice, Nov 23): `binary_callback` 37.7%, `sort_present` 31.4%,
`Op::from_u8` 8.2%, `js_to_number` 8.1% of `sort_builtin`; general comparator:
`call_python` 8–9%, `push_entry` 7% (`memmove` 4%), `execute` 11% (its prologue and
epilogue three quarters of that: `sub sp, sp, #0x850` and saves of x19–x28, d8–d15),
`leave` 5% (its prologue and epilogue), `NativeFloor::capture` 4%, the failed pattern
check 7%. Python `sorted(key=)`: `Merge::copy` 22% with `memmove`, mostly one-item moves.
