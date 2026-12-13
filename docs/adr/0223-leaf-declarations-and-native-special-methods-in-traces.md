# 0223 — Leaf declarations and native special methods in traces

## Context

A native reaches compiled code in one of four ways (docs/roadmap/stdlib-in-rust.md, "How the
JIT sees native code"): an intrinsic, a typed entry (`NativeSig`, ADR 0184), a hand-written
trace body (`MethodDef::with_trace`), or the generic step `CALLG`. `CALLG` costs 13–16 ns per
call (every snapshot slot written back, `pc`/`base` published, everything reloaded), and a
loop that is mostly such steps is not compiled (`mostly fallback`). The standard-library ports
add natives by the hundred, most of them with boxed bodies that never run Python; writing a
typed entry or a trace body for each is the work P4 item 2 would otherwise repeat per native.

Operators had the same gap. The recorder inlines a Python special method as the
interpreter's `CONT_OPERATOR` frame, but a native one (`datetime.__add__`, ported as a method
descriptor with a typed entry) fell through to `CALLG`: `dt + td` took 2.3 µs on HEAD as
Python `_pydatetime`, and would still be a generic step once native.

## Decision

1. **`MethodDef::as_leaf(effects)`** declares that a definition's boxed body runs no Python,
   inspects no frame and keeps the GIL, with at most `effects` (`SigEffects`). With
   `CALLBACKS` or `YIELDS` the body may run Python or release the GIL: the call is recorded
   only at inline depth 0 with every cell published, and never from a slot or operator path.
   Every method of a `#[native(py, open)]` class (ADR 0218) is such a leaf unless it declares
   `#[native(leaf)]`: a port's native costs a helper call in a trace, not a generic step.
   The definition gets one call-table row (`helpers::typed::leaf`): the shared
   trampoline `trace_leaf(th, def, receiver, count, a0, a1)` over `descr::call_def`, with the
   call effects the declared effects map to (pure `CALLN`, read-only `CALLL`, allocating
   `CALLA`, writing `CALLS`, `RAISE` with `ERRCHK`). The recorder calls it at `CALL` and
   `CALL_METHOD` of a native function or method descriptor after every other recorded shape
   declined (typed calls, intrinsics, inline bodies such as `math.sqrt`, fusion producers
   such as `str.split` feeding `join`), right before the generic call
   (`record/calls/declared.rs`): callee identity and definition-word guards, a descriptor's
   receiver type (none when the definition accepts any receiver), at most two values after
   the receiver, of an arity the body takes, fixed at recording (`descr::def_takes`). Nothing
   declines, so no decline guard and no `MISSING` exit; the `pc` is published only when the
   declared effects allocate or raise.
   Most library natives are leaves only for some arguments (an
   `__index__`, a buffer export or a GIL release for long input runs otherwise), so
   `as_leaf_when(effects, &[LeafArg])` names per position the kinds the trace guards: an
   immediate int in a range, a number, an exact `str`, an exact `bytes` up to a length, an
   exact `str` or `bytes`, or anything. Other calls stay generic.
2. **Native slots** (`len()`, truth, `x[k]`) call a slot's typed entry over `Value`s, else
   its leaf body, else its trace body, under the receiver's type guard and the slot's
   definition-word guard.
3. **Native special methods.** When an operator's first protocol step that can act
   (`vm::dunder::native_operator_step`, the interpreter's own order: subclass-first reflected,
   in place, forward, reflected; steps of exact `bool`/`int`/`float`/`complex` receivers whose
   other operand is no number are passed over, as they return `NotImplemented` at once) is a
   native method descriptor or slot wrapper with a typed entry over two `Value`s or a leaf
   body, the recorder guards both instance operands' type versions, the slot's definition
   word, and calls it in the step's argument order. A `Value` result is guarded against
   `NotImplemented` behind a declined snapshot before the instruction: the interpreter then
   runs the whole protocol from the start, and the site is trained away from the native path.
   This requires of every typed special method that it decide `NotImplemented` before any
   effect, which `datetime`'s and the test type's do (they check the operand types first).

## Consequences

- A declared leaf costs a helper call with its declared effects (3–5 ns plus the body) in a
  trace instead of `CALLG`'s 13–16 ns, and a loop of such calls is compiled.
- A wrong declaration is a miscompile: an undeclared write is reordered past loads, an
  undeclared allocation collects without a published `pc`, Python run from a leaf sees a
  stale frame. Each declaration carries the reason it holds.
- A leaf call does not report the `c_call` events of a profiler or `sys.monitoring` turned on
  while the trace runs, as typed calls do not.
- `dt + td` on native `datetime` runs as one typed call under two type guards; `NotImplemented`
  (another operand type at run time) leaves the trace once per site.
- The baseline tier calls a leaf through one helper (`plan::leaf_window`) that checks the
  receiver and the argument kinds and declines to the generic native call, which keeps the
  `c_call` events while a tool is active; a typed entry keeps its typed path (ADR 0184).

## Evidence

- `crates/cli/tests/jit_native_leaves.rs`: a leaf that raises inside a trace, one that allocates
  under `--gc-stress`, a callee replaced mid-loop, a leaf method whose class gains an override
  mid-loop, typed `__add__`/`__radd__`/in-place/`__eq__`/`__lt__`/`__len__`/`__getitem__`,
  `NotImplemented` fallbacks and a subclass's reflected method; outputs equal CPython's for the
  same program over pure-Python stand-ins in every tier, with and without typed calls; the
  traces call the bodies with their declared ops and no `CALLG`.
- HEAD (`/tmp/x2-head/x2`): `operator.index` in a loop 6.5–16 ns, `math.gcd` as `CALLG` 13–16
  ns (roadmap, "What the measurements say").
