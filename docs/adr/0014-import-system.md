# 0014 — The import system and the standard library

> **Superseded in part:** source decoding is no longer limited; the front end decodes PEP 263 declarations through the codec registry (a `# coding: cp1252` file runs as on CPython).

## Context

PLAN.md §2 leaves the import system to Phase 4. CPython's import is `importlib._bootstrap`
in Python, driven by `sys.meta_path`, `sys.path_hooks` and `sys.path_importer_cache`. Programs
and the standard library customise all three. Running importlib's Python bootstrap for every
import is slow, and the interpreter needs a standard library to run against.

## Decision

The importer is native (`crates/vm/src/import.rs`) and takes part in the meta-path protocol.
`sys.meta_path` holds `BuiltinImporter` (native modules, ADR 0008) and a path finder.
`sys.path_hooks` holds a file-finder hook whose finders return source loaders. Inserted finders
and hooks are honoured, and `sys.path_importer_cache` is maintained. When the hooks are
untouched, a fast path resolves and loads directly. `__import__` replaced in `builtins` is
called instead of the default. The standard library is the pinned reference CPython's
unmodified `Lib/`, located at build time from `corpus/ORACLE` (`X2_BUILD_STDLIB`) and
overridable at run time with `X2_STDLIB`. Source files are decoded as UTF-8, Latin-1 or ASCII
(PEP 263 declarations naming other codecs are not yet supported). No bytecode cache is
written (amended: ADR 0033 caches x2's own code); a spec's `cached` names importlib's
`cache_from_source` path under x2's tag `x2-315` (amended by ADR 0079).

## Evidence

x2 and the oracle load the same `Lib/` source files, so pure-Python standard-library
behaviour matches by construction. CPython 3.14 behaviours mirrored in `import.rs`:
`sys.meta_path` is snapshotted per import; empty `meta_path`/`path_hooks` warn
(`sys.meta_path is empty`, `sys.path_hooks is empty`).

## Consequences

- Using CPython's `Lib/` unchanged means every pure-Python module behaves as in the oracle.
  The cost is the native modules they need (ADR 0008).
- Source decoding is limited until a codec-aware tokenizer input lands.
- Speed: imports with untouched hooks never run Python finder code. A bytecode cache of
  x2 code objects is a later optimisation.
- JIT: module loading is a cold path, so nothing to do.

## Alternatives rejected

- Running `importlib._bootstrap` as the importer: correct but slow at start-up and on
  every import.
- A vendored, patched stdlib copy: divergence from the oracle that every test would have
  to account for.
- Ignoring `meta_path`/`path_hooks`: breaks `zipimport`, import hooks and test helpers.
