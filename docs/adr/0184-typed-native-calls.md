# ADR 0184: Typed native calls from compiled code

## Context

A trace reaches most natives only through `CALLG`: the backend writes every snapshot slot
back, publishes `th.pc`/`th.base`, and the interpreter steps the `CALL`; afterwards every
value is reloaded (`docs/design/jit-c-calls.md` §1). `MethodDef::trace` (`TRACE_NATIVE`) avoids
the write-back but still passes boxed `Value`s through a generic helper, and `JsLeaf` /
`MethodDef::intrinsic` are hand-written per builtin. None of the JS runtime's natives has a
trace body, so a JS program pays the full switch on every native call outside the 30 `JsLeaf`
builtins. The Bun compatibility work (`docs/roadmap/bun-compat.md`) adds thousands of natives
and requires each to be cheap from compiled code.

JavaScriptCore solves the same problem with DOMJIT: a native declares a typed signature and
its heap effects, and the optimizing tiers call its C function directly. Bun extended it for
typed arrays and used it for `bun:ffi`'s `ptr()` and `TextEncoder.encodeInto`.

## Decision

1. A `MethodDef` may carry a `NativeSig` (`objects::native_sig`): the address of an
   `extern "C"` entry, whether it takes the running thread first, argument and result kinds
   (`Value`, `Bool`, `I8`…`U64`, `F32`, `F64`, `Ptr`) and an effect set (`PURE`, `READS`,
   `WRITES`, `ALLOCATES`, `THROWS`, `CALLBACKS`). The boxed body stays the definition of the
   semantics; the typed entry must agree with it on every argument the JIT passes.
2. The trace recorder, at a call whose guarded callee has a sig and whose arguments it can
   prove (or guard) to be of the declared kinds without coercion, emits one typed call
   instead of `CALLG`, with call effects derived from the sig: pure calls take part in CSE and
   hoisting, read-only calls are `CALLL`, allocating calls publish `th.pc`/`th.base`, and
   writing or callback calls re-read heap values and re-check version dependencies after
   them. The call's address and signature live in an engine-owned table indexed like the
   static helper table, so verification, the backends and listings treat both alike.
3. The baseline tier calls the typed entry after inline tag checks and falls back to the
   generic call otherwise.
4. `JsLeaf` and `MethodDef::intrinsic` remain for builtins that lower to IR operations rather
   than calls.
5. `bun:ffi` is the first user: each `dlopen`ed symbol is a leaked `MethodDef` whose sig is the
   declared FFI signature. When every argument and the result are ABI-direct, the entry is the
   C symbol itself; otherwise it is a conversion stub. Per-symbol wrappers for the generic
   path are generated as C and compiled in process by an embedded TinyCC, as Bun does, so
   `viewSource` and `cc` behave like Bun's.
6. Every new native ships with a sig or a stated reason it cannot have one (it runs JS
   callbacks it does not own or inspects frames). Existing JS natives are retrofitted in order
   of use.

## Consequences

- Native calls from traces cost a guarded C call instead of a write-back and interpreter step.
- A wrong effect declaration is a miscompile; every sig is tested by running the boxed body
  and the typed entry on the same arguments in every tier.
- TinyCC (LGPL-2.1) is linked into `x2`; its sources are vendored unmodified apart from
  the fork Bun pins, and the license notice ships with the binary. The `tcc` crate
  (`crates/tcc`) vendors oven-sh/tinycc at the commit Bun 1.4.4 pins (recorded in
  `crates/tcc/TINYCC_COMMIT`) and builds it with the `cc` crate, approved here as a build
  dependency. `cargo x dist` installs TinyCC's `COPYING` as `LICENSE-TinyCC.txt` beside
  `LICENSE.txt`, which names the vendored commit and where its source is.
