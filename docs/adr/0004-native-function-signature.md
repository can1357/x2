# 0004 — Native functions use the objects crate's `NativeFn` signature

## Context

PLAN.md §2.9 says native functions "receive `(th, args: *const Value, nargs, kwnames)` pointing
into the caller's stack window and return a `Value` or `Value::ERR`". The objects crate, frozen in
`docs/contracts/objects-api.md` before the interpreter existed, declares builtin methods and
functions as `MethodDef`s whose `NativeFn` variants are
`NoArgs(fn(&mut Rt, Value) -> PyResult<Value>)`, `OneArg(fn(&mut Rt, Value, Value) -> …)`,
`Positional { min, max, f: fn(&mut Rt, Value, &[Value]) -> … }` and
`Keywords(fn(&mut Rt, Value, &[Value], Value) -> …)`, called through `descr::call_native`, which
checks the receiver and the arity with CPython's messages. All builtin types already use it.

## Decision

Every native function, in `objects`, `vm` and `builtins`, is a `MethodDef` with a `NativeFn`:
the runtime as `&mut Rt` (the same pointer as `th`), the receiver (the module for module-level
functions, made with `descr::new_native_function(rt, &DEF, module)`), the arguments as a slice
(positionals, then one value per keyword) and `kwnames`, returning `PyResult<Value>`. The C-ABI
`(th, …) -> u64` form of PLAN.md is kept only for the interpreter's slow paths (D3).

## Evidence

When a call handler calls a native function (`call::call_slow` → `objects::call::call`), the
argument slice still points into the caller's stack window: the zero-copy property PLAN.md wants
is preserved. One calling convention for methods and functions lets `descr::call_native` do the
receiver and arity checks once, with CPython's messages, for every native callable.

## Consequences

- Native code reports errors as `Err(Raised)`; the `ERR` conversion happens at the slow-path
  boundary (`objects::to_abi`).
- Phase 6 (`CALL_NATIVE` quickening) dispatches on the `NativeFn` variant directly, skipping the
  generic `objects::call::call`; the arity check stays in `descr::call_native` or moves into the
  quickened handler.
- Phase 8 (builtin fast entries) can add a variant without changing existing definitions.
- JIT: compiled code calls native functions through the same `call_native` entry or the slow
  paths; neither needs the PLAN.md signature.

## Alternatives rejected

- PLAN.md's raw signature for module-level functions only: two conventions, two arity checkers,
  and conversions in every builtin.
- Rewriting the objects crate's method tables: hundreds of finished, vector-tested definitions
  for no behavioural gain.
