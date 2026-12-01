# 0218 — Python classes from Rust: open classes, protocol calls and module cells

## Context

The standard-library ports (docs/roadmap/stdlib-in-rust.md, "What a port is"; ADR 0217 for the
module half) replace a library module's Python source with Rust that builds the same module.
Its classes must stay what the source makes: heap classes that programs subclass, mix with
their own classes, assign attributes on (`TCPServer.allow_reuse_address = True`), copy and
pickle, whose instances keep their state in instance attributes under the upstream names, and
whose methods find the overrides a subclass, a class assignment or an instance assignment
installed. `#[native]` (ADR 0201) made sealed classes over a Rust payload, and subclassable
ones whose payload hides behind the instance; neither has those properties. ADR 0200 solved the
same problem for Node's classes in JavaScript with open classes, protocol calls through a
property cache, and own properties under Node's names.

## Decision

1. **`#[native(py, open)]`** on an impl block over a unit struct makes a
   `vm::binding::PyOpenClass` (`Type::PY`). `create(vm)` builds the class as its class
   statement does (`vm::class::build_open`): bases resolved (`PyBase::Class`, another open
   class or a payload class, `install`ed; `PyBase::Import`, an attribute of a module imported
   then), `__mro_entries__`, the explicit or derived metaclass, its `__prepare__`, the
   namespace filled through `__setitem__` in body order (`__module__`, `__qualname__`,
   `__firstlineno__`, `__doc__`, the members, `__static_attributes__`), then
   `metaclass(name, bases, namespace)`; `type.__new__` runs `__set_name__` and
   `__init_subclass__`. Each `create` makes a new class and registers it, so a port's `exec`
   (re-run by `reload`) rebuilds its classes; `install` returns the latest.
2. **Methods accept any receiver.** A method is a `method_descriptor` whose definition is
   `MethodDef::any_receiver`: the descriptor's call and `__get__` skip the owner check, and an
   unbound call without positional arguments passes `Value::UNBOUND`, which the binder reports
   as a missing `self`. The descriptor is made before its class exists with `object` as a
   stand-in owner, and `descr::set_method_owner` names the class afterwards (`__qualname__`,
   `__objclass__`, repr). `classmethod`, `staticmethod` (`__new__`, receiver-less functions)
   and `property` are the real objects; the wrappers get their identity from the class's
   module and qualified name (`descr::new_open_wrapper`).
3. **Python's binding, not Argument Clinic's.** `vm::binding::bind` binds a call to the
   member's upstream signature text (parsed by the macro into a `binding::Signature`) with
   CPython's `initialize_locals` rules and the error builders of `vm::call`, so the messages
   are a Python function's. A parameter with a default reaches Rust as an `Option`; the body
   applies the upstream default. The Clinic binder (`builtins::stdlib::clinic`) keeps C
   functions' wording and is not used here: a ported function stands for a Python function.
4. **Protocol calls** (`binding::protocol`): `getattr`, `setattr` and `method` go through a
   per-interpreter table of two-way sets keyed by the name and the receiver type's version,
   the design of `js_runtime::node::ic`, holding the interpreter's own attribute plans
   (`objects::attrs::LoadPlan`, `StorePlan`) and running their per-hit checks (instance-dict
   shadowing, keys versions). `Found::is(Type::PY_X)` tells a port that the lookup found its
   own definition unshadowed, and the port calls the Rust body directly; anything else runs
   through `Found::call`. `super_method` is `super().name` from a Rust method. Each `Name`
   static keeps its last load and store plan in front of the table, and a dict-entry plan
   also answers for another instance whose `__dict__` holds the name at the same entry.
5. **Module cells** (`binding::Global`): a global read at call time goes through a cell on the
   module dict holding the entry's index, valid while that entry's key is the name itself
   (keys versions are not used: a module dict holding a lazy import's placeholder has none);
   assignment and `mock.patch` replace the value in place and are seen at the next read.
6. **Payloads only at the root.** An open class has no payload. A payload class
   (`subclass` on its struct) may be the base of open classes when upstream never mixes that
   hierarchy with another payload-carrying base.

## Consequences

- Ported classes behave as their source's under subclassing, overriding, replacement on the
  class or instance, multiple inheritance, `super()` in both directions, `copy`, pickling and
  argument errors (`crates/builtins/tests/native_class.rs`).
- A protocol call that finds the port's own method costs a table probe, a version compare and
  a shadow check over a direct Rust call; one that finds an override is a Python call.
- `inspect.signature` of an unbound method shows the receiver as positional-only
  (`(self, /, value)`), as for every builtin with a `$self` text signature; bound methods
  match upstream.
- Methods called from compiled traces are generic steps unless the port declares more.
