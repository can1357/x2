# 0193 — Array literals destructured from their registers; the destructuring checks answered inline

## Context

JavaScript array destructuring (`[a, b] = [b, a + b]`, `const [x, y] = pair`) asks the control
helper `_js_control(BindStart, array, n)` whether the pattern may index the array directly.
Traces lower that call (`record/js/control.rs`, behind `Array.prototype`'s keys, which the
`@@iterator` slot invalidates), but the interpreter and the baseline tier still made it: a
`CALL_NATIVE` through `native_cached`, the helper's dispatch and a full `@@iterator` lookup,
about a quarter of `tuple_unpack`'s interpreter time, after building an array literal that
only the pattern ever reads.

## Decision

- The frontend binds an array pattern to an array literal without holes or spreads (a
  destructuring statement or declaration) from the literal's element registers behind one
  `JsControl(ArrayIntact)` check, a new operation answering whether
  `Array.prototype[Symbol.iterator]` is still the builtin `values`. The array is made, and the
  pattern destructures it as before, only when the check fails. Nothing else can reach the
  literal, so its builtin iteration would read exactly those values and has no `return`.
- The control helper carries `Intrinsic::JsControl`; its `CALL_NATIVE` plan
  `NATIVE_JS_CONTROL` answers `BindStart` of an array the pattern indexes directly and
  `ArrayIntact` inline (`js_runtime::control_quick`), in the interpreter and through the
  baseline tier's `native_cached` call. Traces lower `ArrayIntact` to `true` behind the same
  keys guard as `BindStart`.
- `iterator_property` reads an exact array's (without own properties) or string's `@@iterator`
  from its prototype's slot first.

## Evidence

Investigation profile `target/profile/TupleUnpack/` (static: the helper's call stack about 25%
of samples; turbo: 59% in helpers below the stepped call before the trace lowering landed).
Regression tests: `crates/cli/tests/jit_destructure.rs` (node's output in every tier, also
with `Array.prototype[Symbol.iterator]` replaced and restored; no `CALLG`/`NEWLIST` in the
literal's loop).
