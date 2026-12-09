# Typed storage: lists of ints or floats, typed instance slots

Study for "typed storage: lists of ints or floats without boxes, instance
slots holding unboxed floats, so numeric traces load and store machine values". Decision in
ADR 0080. Measurements: release build `target/x2-1912` (arm64, M-series), 2026-11-17; raw
data, scripts and disassembly in `target/scratch/TypedStore/`.

## 1. What a list element and an attribute cost today

`Value` is NaN-boxed (`docs/contracts/value.md`): a float is its raw IEEE bits (V5: NaNs
canonical), an exact int in `[-2**46, 2**46)` is a tagged immediate (V3), `bool` has its own
kind, and int subclasses are `OBJ` heap objects. A list's storage is a `*mut Value` array
(`crates/objects/src/list.rs`); an instance attribute is a `Value` slot after the header
(`crates/objects/src/instance.rs`, shared keys). So there is no box to remove: a float in a
list or a slot is already the 8-byte machine double, an int is one shift away from an `i64`.
PyPy's list strategies exist to avoid a heap `W_FloatObject` per element; x2 never had one.

What a trace still does per access (from `--jit-dump=ir,mcode`, disassembled):

| access | IR | arm64 per access |
|---|---|---|
| `a[i]`, float list | `ABC`, `AREF`, `ALOAD`, `UNBOX flt` | `cmp; b.ls` (bounds) + `ldr` + `lsr; add; tbnz` (tag guard) + `fmov d, x` = 7 |
| `a[i]`, int list | `ABC`, `AREF`, `ALOAD`, `UNBOX int` | bounds 2 + `ldr` + `asr; cmn; b.ne` + untag = 7 |
| `a[i] = f`, float into list | `ASTORE` | `str d` (no box, no barrier: floats are not heap references) |
| `self.x`, float slot | `UGE` (slot count from `hdr.aux`), `IREF`, `ILOAD`, `NE UNBOUND`, `UNBOX flt` | 2 + 1 + 2–3 + 3 + 1 ≈ 10 |
| `self.x = f` | `ISTORE` | `str d` |

A per-list element-kind tag or a typed slot would remove the tag guard and the `fmov` (4
instructions per load); stores are already machine stores. Bounds checks, slot-count checks
and the `UNBOUND` test are independent of typing.

### What the guard costs on this core

`target/scratch/TypedStore/guard.c`: the same loops in C over `double` vs NaN-boxed `u64`
with x2's exact guard sequence, bounds check in both, no vectorisation.

| loop | raw | NaN-boxed + guard |
|---|---|---|
| `s += a[i]` (latency-bound reduction) | 0.58 ns/elem | 0.59 ns/elem |
| `c[i] = a[i]*b[i] + c[i]` (throughput-bound, 3 guards) | 0.30 ns/elem | 0.63 ns/elem |

Guards are free behind a loop-carried floating-point dependency and cost about 0.1 ns each
when the loop is throughput-bound. x2 itself on the throughput-bound loop (`fmap.py`, three
1000-float lists, 2·10^8 elements) runs 1.07 ns/elem; its 40-instruction loop has 12
instructions of guard + `fmov`, so typed float lists would make that synthetic loop about 30 %
faster. The reduction (`fsum.py`) runs 1.3 ns/elem and would not change.

## 2. Where the target kernels spend their time

Wall time (s), whole program, `--jit=on`:

| kernel | CPython 3.15.2 | x2 `--jit=off` | x2 `--jit=on` |
|---|---|---|---|
| `bench/nbody.py` | 0.99 | 0.56 | 0.16 |
| `bench/spectral_norm.py` | 1.06 | 0.25 | 0.08 |
| `bench/float_ops.py` | 1.37 | 0.53 | 0.09 |
| `bench/fannkuch.py` | 1.20 | 0.87 | 0.37 |
| `bench/micro/list_ops.py` | 0.35 | 0.06 | 0.04 |

Self time from `sample` on long-running variants (`*_long.py`, 3 s each), machine code of all
traces aggregated as "mcode":

| kernel | mcode | largest costs outside mcode |
|---|---|---|
| nbody | 29 % | iterator and tuple construction for `for k, d in enumerate((dx, dy, dz))` and `bodies[i + 1:]`: `iterators::construct` 7 %, `call_native` 6 %, `seqiter::new` 5 %, `typeops::initialize` 4 %, `call_with_self` 4 %, `instance::new` 4 %, `pow` 3 %, `container::iter` 3 % |
| spectral_norm | 40 % | `sum(<genexpr>)` feeding: `SumState::native` 17 %, `generator::feed_item` 16 %, `jit::helpers::feed` 12 %, `feed_traced` 6 % |
| float_ops | 24 % | GC marking of 80 000 `Point`s and their list: `Heap::mark` 14 %, `trace_object<Instance>` 12 %, `trace_object<List>` 8 %; `sin` 9 %; `instance::new` 8 % |
| fannkuch | 31 % | `jit::helpers::list_reverse_range` 35 % (the reversal itself), `slice::unpack_parts` 5 %, `range::new` 4 % |
| list_ops | 23 % | list growth: `Heap::alloc_slow` 18 %, `memmove` 15 %, `munmap` 15 %, `mmap` 8 % (a 1000-item list outgrows `MAX_SMALL_SIZE` = 8192 bytes, so its buffer becomes a large mapping) |

Inside the machine code, guard + `fmov` share of the loop instructions: nbody trace 3 96 of
498 (19 %), trace 9 384 of 2073 (19 %; both loops also make 4 and 18 helper calls);
spectral_norm one `UNBOX flt` per `v[j]` against a generator round trip per element;
fannkuch and list_ops one int guard per element. float_ops' `normalize`/`maximize` loop
does 6 float slot loads per point.

Upper bound of the gain = mcode share × guard share × (fraction of guard cycles not hidden):

| kernel | typed lists or slots, best case | what removes the most time instead |
|---|---|---|
| nbody | ≤ 4 % | virtual iterators/tuples and allocation sinking for the inner `enumerate` loop and the slice |
| spectral_norm | ≤ 1 % | consuming a generator expression inside the trace instead of feeding it |
| float_ops (slots) | ≤ 2 % | cheaper GC marking of instance-heavy heaps; inline instance allocation |
| fannkuch | ≤ 2 % | faster `list_reverse_range`; sunk range iterators |
| list_ops | ≤ 2 % | list buffers above 8 KiB without a mapping per growth step |
| synthetic float-list map | ≈ 30 % | typed float lists (only case where it dominates) |

## 3. Options

**A. List strategies (PyPy): separate `i64`/`f64` arrays with transitions to `Value`.**
No memory saved (an element is 8 bytes either way, never boxed); removes only the tag guard.
Every generic consumer would convert: GC tracing (`List::trace` scans `Value`s; a typed
array must not be scanned or must be skipped by strategy), the write barrier (stores of
non-heap values skip it already), `items_slice` callers across `objects`, `builtins`, `vm`
and `jit` (141 files outside `list.rs` handle `Gc<List>` or its items), sort (`list.rs`
sorts `Value`s with `rich_compare`), slices and concatenation, `list.__iter__`/`seqiter`
(`FLOAD seqit.sequence` + `ALOAD`), pickling and `copyreg`, the C API (`PyList_GET_ITEM`
pins a `Value` under `PinKey::Index`, `_PyX2_ListItems` fills a `PyObject *` array: both
would box first), `sys.getsizeof` (`cap * 8` unchanged). Identity, bools, int subclasses
and NaN payloads stay correct only because the kinds already separate them (bool kind 2,
subclasses `OBJ`, V5 canonical NaNs, V6 `is` = bit equality). Rejected: all of the cost of
A, none of its usual benefit.

**B. Element-kind hint per list (`Value` storage unchanged).** One byte in `List`'s padding
(after `sorting`/`modified`, offset 42; size unchanged): `Empty`, `Float`, `Int`, `Mixed`,
only ever weakened by a store of another kind, reset to `Empty` when the list empties. A trace
guards `list.kind == Float` once per list (hoisted when the list is loop-invariant and the
loop has no call that can store into it) and emits `flt ALOAD` (`ldr d`) without per-element
guard. Every writer must keep it: all 28 raw item writes in `list.rs` (`append`, `insert`,
`extend`, `setitem`, `set_slice`, `set_item_unchecked`, `concat`, repeat, `copy_slice`, sort
writes back a permutation: unchanged kind), `LIST_APPEND`/`BUILD_LIST` paths in the
interpreter, `jit::helpers` writes (`list_reverse_range` keeps it), recorder `ASTORE`s
(`record/access.rs`; a store of a value of another kind emits the weakening `FSTORE`), the C
API (`PyList_SetItem`, `PyList_SET_ITEM` write-back, `_PyX2_ListItems` write-back), pickle
and `copy` reconstruction, and `opt/mem.rs` needs `list.kind` as its own
alias class so `ASTORE`s of floats do not reload it. A missed writer yields a trace that reads
an int's or a heap pointer's bits as a double: silently wrong arithmetic, not memory-unsafe
(only `Float`/`Int` would be trusted, never a heap kind). Gain on the target kernels ≤ 4 %
(table above); ≈ 30 % only on throughput-bound float-list loops.

**C. Typed instance slots (shape records "slot i always holds a float").** The shared keys
(`Type::shared_keys`) would carry a per-slot kind; a store of another kind must weaken it and
invalidate every trace that relied on it (a dependency registry, the TODO item "guards
replaced by invalidation"). Removes 4 of the ≈ 10 instructions per float slot load. float_ops
spends 24 % in mcode and over a third in GC; gain ≤ 2 %. The other 6 instructions are
removable without typing (§4).

## 4. Cheaper fixes for the same instructions (no object-model change)

Observed in the same dumps; reviewed against the JIT study:

- **Typed guarded slot loads (recorder).** A slot load emits `val ILOAD`, `NE x K(UNBOUND)`
  (snapshot at the attribute load) and `UNBOX flt x` (next snapshot). When the recorded value
  is a `flt`/`int`, emit the `ILOAD` typed and guarded instead: one guard fails on `UNBOUND`
  and on any other kind, at the earlier snapshot (an earlier exit is always correct; the
  verifier already accepts guarded typed `ILOAD`s). float_ops: 3 per point in `normalize`,
  3 in `maximize`. Owner: the access lowering in `record/access.rs`.
- **`NE (BOX f) K(UNBOUND)` with `f` a `flt`/`int` folds to true**: a boxed number is never
  the sentinel (float_ops `maximize`: 3 per point). `opt/fold.rs`.
- **ABC widening** (LuaJIT): for several `ABC len K(c)` on the same `len` ref, raise the first
  check's constant to the largest and drop the later ones; `fold.rs` already drops a later
  check dominated by an earlier equal-or-larger one, the widening is the missing half. Same
  for `UGE (aux & mask) K(c)` on the same masked ref (nbody: `a[0]`…`a[6]`, 18 bounds checks
  in trace 3; float_ops: 3 slot-count checks per point). `opt/fold.rs`.
- **Module and builtins lookups as dict-entry loads (recorder).** `math` and `max` are
  reloaded and re-guarded after every instance `ISTORE` (float_ops: 3 times per point)
  because they are `XLOAD KPTR` raw loads, which `opt/mem.rs` cannot prove disjoint from an
  instance. Addressing the value slot as `ALOAD (AREF (FLOAD Kdict dict.entries) KI64 k)` puts
  it in the dict-entry alias class, so instance stores no longer kill it and the loop
  optimiser hoists the `dict.entries` load (it dies only at calls). Owner: global/module
  loads in `record/access.rs`.

## 5. Decision

- A (list strategies): **not worth it**, rejected.
- B (element-kind hint): **not worth it now**. Reconsider when the costs in §2 are gone and
  machine code dominates nbody-like kernels; the design above is the one to build then.
- C (typed slots): **not worth it**, rejected; §4 removes most of its instructions.
- The TODO item is closed by ADR 0080; §4's changes and §2's hotspots go to their owners.

## 6. What was built instead

- §4: typed guarded slot loads (`record::access::bound_load`), `NE (BOX f) K` folds
  (`opt::fold::eq_box_k`) and constant `ABC`/`UGE` widening (`opt::fold::widen_k`); the
  float_ops point loop keeps one slot-count check and one guard per float attribute.
- fannkuch: `list::reverse_range` (one barrier per reversal, slice swap) behind
  `list_reverse_range`; the reversal micro-loop runs 31 % faster.
- nbody: an exact `enumerate` over a list or tuple is a `NEWOBJ` the sink pass removes
  (`record::calls::new_enumerate`), instead of the generic type call (23 % less CPU time),
  and `iter()` of an exact `enumerate` or `zip` is the object itself, not a `CALLG`, so the
  enumerate does not escape (another 21 %).
- `iter()` of an exact list or tuple is a sinkable `NEWITER` allocation, and the sink pass
  removes it together with the tuple it iterates and the `enumerate` holding it (nested
  sinking). Instructions retired (`target/insn.py`, x2-w8 without and with it): nbody
  2363M → 1892M (−19.9 %), raytrace 4710M → 4358M (−7.5 %); chaos, fannkuch, listcomp,
  for_range, list_ops, spectral_norm within ±0.4 %. (An earlier "no gain" reading compared it
  with itself: the variable that enabled it had leaked into the measuring shell.) Iterators
  made in an entry trace and consumed by the linked loop trace (nbody's slice and `range`
  iterators) still allocate: an allocation does not sink across a trace link
  (`docs/design/sinking-across-links.md`).
- spectral_norm: `sum()` of a float generator adds into the sink's `objects::FloatSum` in the
  trace (`record::iter::float_sum_add`, a two-sum with the same error term as `sum()`'s
  Neumaier step) instead of calling the `feed` helper per item.
- float_ops: its collector time is majors reclaiming points promoted after one minor; the
  promotion policy belongs to the objects crate.
