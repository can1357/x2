# 0116 — The native file loaders are `importlib.machinery`'s classes

## Context

x2's path finder and file loaders are native (`crates/vm/src/import.rs`): start-up does not
execute `importlib/_bootstrap_external.py`, which is loaded only when something imports
`importlib`. Their classes carried CPython's names (`_frozen_importlib_external.SourceFileLoader`)
but derived from `object` alone, while `importlib.machinery.SourceFileLoader` was the Python
class of `_bootstrap_external`. So `isinstance(spec.loader, importlib.machinery.SourceFileLoader)`
was `False` for every source module, and `importlib.abc` registrations did not cover them:
`modulefinder._find_module` classified every module as a search error (test_modulefinder, 16
failures), and `type(spec.loader).__mro__` was `(SourceFileLoader, object)` where CPython has
`(SourceFileLoader, FileLoader, SourceLoader, _LoaderBasics, object)`. The default file finder
had no entry for sourceless `.pyc` files (CPython's `SourcelessFileLoader`).

## Decision

- When `_frozen_importlib_external` loads, each native file loader class (`SourceFileLoader`,
  `SourcelessFileLoader`, `ExtensionFileLoader`) takes the bases of the Python class of the same
  name (`objects::typeops::graft_bases`: same instance layout, a `__dict__` over `object`),
  receives the methods that Python class defines itself and the native one lacks
  (`SourceFileLoader.path_stats`, `set_data`, `_cache_bytecode`;
  `SourcelessFileLoader.get_code`, `get_source`), and replaces it in the module, so
  `importlib.machinery` re-exports the native class. MROs, `isinstance` and the
  `importlib.abc` registrations are CPython's. Nothing changes before `importlib` is
  imported, so start-up does no extra work.
- A subclass of `SourceFileLoader` gets CPython's `get_code`, `get_source`, `is_package` and
  `exec_module` (`super()` past the native class), which call its overrides of `get_data`,
  `path_stats`, `source_to_code`; the exact class keeps the native methods.
- The import system's native classes (`BuiltinImporter`, `PathFinder`, `FileFinder`, the three
  file loaders, `NamespaceLoader`, `_NamespacePath`, `ModuleSpec`) are mutable, as CPython's
  Python classes are (import-hook libraries such as ddtrace assign `get_code` to them). Every
  path that runs a native method directly instead of looking it up (`find_spec`,
  `create_module`, `exec_module`, `__init__`, `_fill_cache`) first checks that the class (MRO
  lookup) and the instance `__dict__` still hold the native method, and otherwise calls what
  is there. A source loader whose `get_code` was replaced (on the instance or the class) runs
  CPython's `exec_module`, which calls it.
- The default file finder tries `.pyc` after source files and extension modules, as CPython's
  `_get_supported_file_loaders` orders them. The native `SourcelessFileLoader` has only a
  constructor, which imports `_frozen_importlib_external` first; the rest is CPython's code.
  A `.pyc` written by x2 (`py_compile`, `compileall`: x2's `MAGIC_NUMBER` and `marshal`
  format) imports. A CPython `.pyc` fails `_classify_pyc` with
  `ImportError: bad magic number in 'name': b'...'`, the error CPython gives a `.pyc` of
  another version: CPython bytecode cannot run on x2.

## Consequences

- `type(spec.loader) is importlib.machinery.SourceFileLoader` and the MRO match CPython.
  `FileLoader.__eq__`/`__hash__` (by `__dict__`) now apply to native source loaders.
- Native loaders do not support weak references (CPython's do: they are heap classes).
- `AppleFrameworkLoader` still derives from the Python `ExtensionFileLoader` that
  `_bootstrap_external` defined (iOS only).
- Every module search stats one more candidate (`<name>.pyc`) per path entry that misses.
