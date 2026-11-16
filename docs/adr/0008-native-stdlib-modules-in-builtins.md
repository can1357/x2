# 0008 — Native standard-library modules are lazily initialised Rust modules

## Context

PLAN.md §2 describes the interpreter core but not how CPython's C extension modules
(`_io`, `_sre`, `_collections`, `_weakref`, `math`, …) are provided. CPython builds them as
extension modules, most of them multi-phase (PEP 489): each import of a fresh module
object runs `Py_mod_exec` and, for modules with heap types, creates a new set of type objects
per module object. The `vm` crate cannot depend on the `builtins` crate, and the start-up cost
of building ~30 modules eagerly would be paid by every program.

## Decision

Every native module is a Rust module under `crates/builtins/src/stdlib/` exposing
`init(vm) -> PyResult<Value>`. `builtins::stdlib::register` enters each initialiser in the
interpreter's Rust-only table with `vm::import::register_native` (multi-phase) or
`register_native_single_phase`; `VmThread::register_native_initializer` stores a
`vm::native::NativeModule { init, phase }`. Nothing is built at start-up; the importer's
`BuiltinImporter` calls the initialiser on the first import, and `sys.builtin_module_names` is
the sorted table plus `builtins` and `sys`. Types a module defines are created once per
interpreter and registered under `TypeKey`s; per-interpreter values live in `StateKey` slots
(`docs/contracts/vm.md` §2.1). A multi-phase module removed from `sys.modules` and imported
again is a fresh module object that shares those types.

## Evidence

Start-up builds only `builtins` and `sys`. CPython 3.14.6 creates distinct heap types per
module object for multi-phase modules (probed: after `del sys.modules['_csv']`, a re-imported
`_csv.Dialect is` the old one is `False`); no corpus test depends on that identity.

## Consequences

- Accepted deviation: types are per interpreter, not per module object, so
  `isinstance` across a re-import succeeds where CPython's fails.
- Adding a module is one file and one `register_native` line; no vm change.
- Speed: handlers and native methods find a module's types in O(1) through `TypeKey`;
  nothing on the hot path consults the module object.
- JIT: native types are stable per interpreter, so type guards on them never need
  invalidating on re-import.

## Alternatives rejected

- Eager construction at start-up: start-up cost for every program.
- Per-module-object types (CPython's multi-phase model): needs per-module type storage and
  invalidation for every handler and cache that checks those types, for an observable
  difference no program in the corpus relies on.
- Modules in the `vm` crate: the vm would grow the whole standard library and a
  dependency on the I/O and OS layers.
