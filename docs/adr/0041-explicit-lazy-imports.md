# 0041 — Explicit lazy imports (PEP 810)

## Context

CPython 3.15 adds `lazy import` / `lazy from … import`, `__lazy_import__`, `sys.lazy_modules`,
`sys.{get,set}_lazy_imports[_filter]`, `-X lazy_imports`, `__lazy_modules__` and
`ImportCycleError`. The standard library itself uses lazy imports (`site.py`, `traceback`,
`collections`, …), so every program's `sys.lazy_modules` depends on getting them exactly right.
CPython 3.15.2 implements them in `Objects/lazyimportobject.c`, `Python/import.c`
(`_PyImport_LazyImportModuleLevelObject`, pending submodules) and `Python/ceval.c`
(`IMPORT_NAME` oparg bits, reification in `LOAD_NAME`/`LOAD_GLOBAL`).

## Decision

- Bytecode: `IMPORT_NAME [ABC(W, R, FLG) + N]` carries CPython's two mode bits in `C & 3`
  (0 plain, 1 `lazy`, 2 never lazy) and the level in `C >> 2`; the fromlist is `R[B]`. The
  level no longer occupies a register. No new opcode.
- The runtime is a line-by-line port of the 3.15.2 C code in `crates/vm/src/import/lazy.rs`:
  the `lazy_import` native object (root or projection), `__lazy_import__`, the filter, the
  `all`/`normal` mode, `__lazy_modules__`, the pending-children table that makes `pkg.child`
  load on attribute access after `lazy import pkg.child`, `sys.lazy_modules` bookkeeping,
  reification with binding replacement, error causes/notes, cycle detection.
- Reification points are CPython's: `LOAD_NAME`, `LOAD_GLOBAL`, `LOAD_FROM_DICT_OR_GLOBALS`,
  `LOAD_FROM_DICT_OR_DEREF` and `module.__getattribute__`. Caches stay correct the way CPython's
  do: the objects crate gives a dict keys version 0 when a placeholder overwrites an entry
  (CPython's module-dict watcher), and the global and module-attribute specialisers refuse to
  cache a placeholder.
- The native importer calls `_imp._set_lazy_attributes`'s logic after every fresh load and
  finishes pending child bindings for already-loaded modules, as the 3.15 bootstrap and
  `PyImport_ImportModuleLevelObject` do.

## Evidence

Probed on 3.15.2 (`crates/builtins/tests/lazy_imports.rs` programs pass unchanged on the
oracle): which operations reify (name and global loads of any binding holding a placeholder,
module attribute access, `from m import x`, `import *`) and which do not (`globals()[k]`,
`dict.get`, `items()`, `vars()`, `dir()`, `object.__getattribute__`, `del`, rebinding);
`sys.lazy_modules` contents at each step for plain, dotted, aliased and from-imports; error
texts of `sys.set_lazy_imports*`, `__lazy_import__`, the `lazy_import` type; causes, notes and
traceback lines of resolution errors; `ImportCycleError`; mode `'all'` and `__lazy_modules__`
eligibility (module level only; never inside `try`, functions, classes or for `*`).

## Consequences

Deviations from CPython:
- CPython's suppressing module lookup (`PyObject_GetOptionalAttr`, where a placeholder being
  resolved reads as missing) is reached through `attribute::getattr_opt` (the runtime's
  `ModuleGetattrOpt` hook, `modules::getattr_opt`): `hasattr`, `getattr(o, n, default)`,
  from-list checks and `IMPORT_FROM`. Optional lookups that x2 routes through
  `attribute::getattribute_opt` (the `__getattr__` pre-step of other types) do not take it.
- `__context__` is chained by x2 when an error first leaves a frame; when a resolution error
  raised natively has not left one yet, the currently handled exception is taken as its context
  for the cause-or-note decision, which is what CPython's eager chaining sees.
- The pure optimisation `lazy_import_replace_child` is not ported (CPython documents it as safe
  to skip).
- Recursion limits on deep placeholder chains use the native stack check, not the Python
  recursion counter.
- The `spec._initializing` probe of `sys.lazy_modules` reads the spec's own namespace for every
  spec type (CPython: only specs with inline values; others stay tracked).
- Also in the 3.15 importer update: the native `PathFinder.discover`, `FileFinder.discover` and
  `FileFinder._find_children` (new in 3.15) compute their results when called and return list
  iterators; CPython's are generators, so an invalid `parent` raises at the call, not at the
  first `next()`.

Speed: generic `LOAD_GLOBAL` tests its value's type flag once before specialising; cached
global and module-attribute hits are unchanged.

## Alternatives rejected

- Two new opcodes `IMPORT_LAZY`/`IMPORT_EAGER`: the opcode space is nearly exhausted and the
  flag field mirrors CPython's oparg.
- Reifying in dict reads (`dict.__getitem__` on module dicts): CPython does not, and programs
  observe the placeholder through `globals()`.
