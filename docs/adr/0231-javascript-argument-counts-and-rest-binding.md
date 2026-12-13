# 0231 — JavaScript argument counts without an `arguments` object, and direct rest binding

## Context

A JavaScript function that reads `arguments` got an unmapped `arguments` object in every
call (`CodeFlags::JS_ARGUMENTS`): an allocation and the generic binder, and a frame the
tiers could not bind directly. Node's library, and ordinary code, mostly reads only
`arguments.length`, as a missing-argument check (`if (arguments.length < 1) throw …`), so
each `URLSearchParams.get` paid for an object nobody looked at: 104 ns traced and 116 ns
interpreted for one such method (node 4). And a class constructor with a rest parameter
left `JsNewPlan`'s class plan, so its `new` took the generic construct.

## Decision

1. **Argc-only functions.** The TypeScript front end counts, per function, the references to
   its implicit `arguments` and those that are the object of a `.length` read in a value
   position (not an assignment target, `delete`, call callee or tag). A function whose every
   reference is such a read, with no `debugger` in it or in a function nested in it (direct
   `eval` references `arguments` itself), compiles with `CodeFlags::JS_ARGC` instead of
   `JS_ARGUMENTS`: the hidden parameter slot after the formals, where `JS_ARGUMENTS` keeps
   the object, holds the count of explicit arguments as an int, and `arguments.length` is a
   plain load of it. A nested arrow's `arguments.length` reads its owner's slot through the
   usual capture. Without an object, such a function's parameters can also be captured by
   value (codegen.md, cells).
2. **Every call path writes the count** (`call::argc_value`): `call::bind` and its fast path
   (`binds_argc_only`), `call::bind_js_rest`, `bind_js_params` (`JsEntry::argc`),
   `js_new_from_frame`, the baseline tier's direct call (`push_argc_call`, which requires a
   prepared entry), and the trace recorder: an inlined callee and a traced `new` get the
   count as a constant, a direct trace call writes it with its parameters.
3. **Rest binding** (`call::bind_js_rest`, `Param::JsRest`): `bind_js_rest` also handles
   `JS_ARGC` alongside `VARARGS`, writing the formals (missing ones `undefined`), the fresh
   rest array and the count slot without the general binder. Direct trace calls bind rest
   parameters through `Param::JsRest` (`NEWLIST`, sinkable) and the count slot. A traced
   `new` of a rest-parameter constructor declines to the runtime.
4. **`new` of a rest-parameter class** takes `JsNewPlan::arity`'s class plan through
   `prepare_init`, so the construct stays on the fast path.

## Consequences

- `arguments.length` reads cost a slot load in every tier without allocating an `arguments`
  object.
- Behaviour is node's: `arguments.length` counts explicit arguments, receiver excluded,
  including `undefined` ones and excess ones; any other use of `arguments` (indexing,
  spreading, passing it on, `arguments.length = n`, `delete arguments.length`, `debugger`)
  keeps the real object. A function's `length` property is unchanged.
- `JS_ARGC` code counts the slot in `param_count` and blocks `exact_arity` (`NO_FAST_ARITY`),
  as `JS_ARGUMENTS` does; the two flags are exclusive. `dis` prints `JS_ARGC`.
- Fixture: `crates/cli/tests/data/js_arguments_length.js` (outputs from node) in all tiers.
