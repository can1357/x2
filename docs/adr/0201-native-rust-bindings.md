# 0201 — `#[native]`: Rust natives for Python and JavaScript on x2's call window

## Context

A native is written twice when both languages need it (`math.isfinite` and `isFinite`), each
time with hand-written argument reads, conversions, arity handling and a table entry. Classes
add a type spec, a payload trace and accessor plumbing. Generic binding layers
([napi-rs](https://napi.rs/docs/concepts/function), [PyO3](https://pyo3.rs/main/function.html))
solve the writing but target a foreign ABI: handles, an argument array and copied strings.

## Decision

One attribute, `vm::binding::native`, on a function, a struct or an inherent impl block.

- From napi-rs: one attribute for every item kind, typed conversion traits at the boundary,
  camelCase names in JavaScript. From PyO3: the signature selects the calling convention,
  every function of an impl block is a member, `#[getter]`/`#[setter]`, and registration is
  explicit.
- Neither ABI. The macro emits ordinary `MethodDef`s over the existing `NativeFn` variants,
  one per language, each with that language's arity and conversion rules. The existing
  tables keep ownership of names, order and metadata.
- A class is a static type over a native payload (ADR 0010), one per language over the same
  Rust type. The payload's trace is derived field by field; a field the derivation cannot
  prove safe does not compile.
- Two layouts. A sealed class (the default) holds the payload inside the instance and is
  built by `__new__`. `subclass` on the struct keeps the payload in an object behind one
  hidden instance field, as `Map` and `Set` keep their tables, and splits construction:
  `__new__` allocates the class being constructed, `__init__` runs the Rust constructor.
  That is what a JS `extends` needs, since the constructor's arguments arrive with
  `super(...)`, after the instance exists; it is opt-in because it costs an allocation and
  a load.
- A function declared `pure` over machine scalars also gets a `NativeSig` (ADR 0184) and a
  register-window guard, so quickened bytecode and both JIT tiers call it without boxing.
- `syn` 2, `quote` and `proc-macro2` are approved for `crates/pybi`, built for the
  host only. Rust's own syntax tree gives spanned errors without a second grammar.

## Consequences

- Calls convert from the caller's slots, left to right. A string parameter is the VM string
  (lone surrogates included); a variadic tail is a slice of the caller's slots. No
  `Vec<Value>`, host string, handle arena or second object representation.
- No name-only compiler rewrite: globals and module attributes stay replaceable, and the
  typed paths guard the callee's identity and definition. Purity is a promise about the Rust
  body; conversions still run user code where the language requires it.
- A guest value a method replaces is a `Slot` field, stored through its own instance
  (`this: This`) so the write barrier names it; growing state lives in a guest collection.
- A subclassable class covers `class X(Base)` and `class X extends Base`. ES5 inheritance
  (`Base.call(this)`) and methods called on receivers that are not instances are the open
  classes of ADR 0200, which Node's `EventEmitter` and streams use.
- See [the binding contract](../contracts/builtins.md#declaring-rust-natives-native-adr-0201).
