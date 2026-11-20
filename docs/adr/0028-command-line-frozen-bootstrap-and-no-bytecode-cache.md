# 0028 — Command line, frozen importlib bootstrap, no bytecode cache

## Context

CPython users run `python -c`, `python -m`, `python -` and the flags `-O -u -E -I -s -P -X
-W`; standard-library code (`zipimport`, `importlib`, `runpy`, `pkgutil`) imports
`_frozen_importlib` and `_frozen_importlib_external`, which CPython freezes into the binary.
x2's importer is native (ADR 0014) and never reads or writes `.pyc` files, but
`sys.implementation.cache_tag` was `'x2-314'`, so `importlib.util.cache_from_source` and
`py_compile` tried to produce bytecode and failed late (`ValueError: unmarshallable object`
after creating `__pycache__`).

## Decision

- `vm::program` parses the command line as CPython 3.14.6 does for the options x2
  implements, reads the `PYTHON*` environment, and runs scripts, `-c`, `-m` (through
  `runpy._run_module_as_main`) and stdin. Flags live on the thread (`program::flags`) for
  `sys.flags`, the standard streams and the compiler. `-i` and `-v` are not implemented
  (there is no REPL, and import tracing is not cheap); stdin is always read to the end, even
  from a terminal.
- `_frozen_importlib` and `_frozen_importlib_external` execute the pinned standard library's
  bootstrap bytecode under those names on first import, followed by CPython's `_install` steps
  minus the Python finders: the native `BuiltinImporter`/`PathFinder` stay in `sys.meta_path`.
  The build compiles and verifies those units before embedding them; an `X2_STDLIB` override
  or active audit callbacks keep the source/cache path. The spec origin is `frozen`.
- The other modules CPython 3.14.6 freezes (`_imp._frozen_module_names()`: `os`,
  `posixpath`, `runpy`, `codecs`, `io`, `abc`, `stat`, `site`, `zipimport`,
  `importlib.util`, ...) load from the standard library as before, but their code is named
  `<frozen NAME>` when the file is the standard library's own, so tracebacks and warnings
  print `File "<frozen os>", line 709` without a source line as CPython does; their spec
  origin and loader stay the native file loader's (CPython: `frozen`, `FrozenImporter`).
- *Superseded by ADR 0079:* `sys.implementation.cache_tag` is `'x2-315'`; importlib's own
  loaders, `py_compile` and `compileall` read and write `__pycache__/<stem>.x2-315.pyc` files
  of marshalled x2 code under x2's own magic number, and a spec's `cached` is that path.
  (Was: `cache_tag` `None`, so `SourceLoader.get_code` skipped `.pyc` files and
  `cache_from_source` raised `NotImplementedError`.) `sys.dont_write_bytecode` follows `-B`
  (ADR 0033); `sys.flags.dont_write_bytecode` reports `-B`.

## Evidence

Probed on 3.14.6: argument and `sys.path[0]` rules, `__main__` globals and their order,
usage and fatal-error texts, `PYTHONPATH` normalisation, warning-option order (first
occurrence kept), `-x` line numbering, `linecache._register_code` for `-c`. With the
frozen modules present `importlib/__init__.py` takes the same branch as CPython, so
`importlib._bootstrap` is `_frozen_importlib` and classes print as
`<class '_frozen_importlib.ModuleSpec'>`.

## Consequences

- Deviations from CPython: `cache_tag` is `'x2-315'` (ADR 0079; was `None`, so code that
  built `.pyc` paths got `NotImplementedError`); the native importer's `ModuleSpec` and loaders
  are not instances of the Python bootstrap's classes (pre-existing); `-i`/`-v`/`--help-*`
  are rejected; `-X dev` only sets the flag and the `default` warning filter.
- Async-generator finalisation at exit differs from CPython only where CPython's teardown
  order hides output: a hook or generator kept alive by a Python finalizer hook that holds
  `__main__` globals is finalised by CPython after `sys.stdout` is gone, so its prints
  vanish; x2 runs it while the streams work. Never-awaited `asend`/`athrow`/`aclose`
  warnings are reported when the collector finds the awaitable dead, so their location is
  the line running at that moment, not the line that dropped it.
- Speed: none on the hot paths; the bootstrap modules load only when imported.

## Alternatives rejected

- Native `_frozen_importlib` modules re-implementing the bootstrap API: hundreds of
  functions and classes that the unmodified Python source already provides.
- Replacing the Python bootstrap's `ModuleSpec`/loaders with the native types: the native
  types do not implement the full subclassable loader API.
- Keeping a cache tag and teaching `marshal` x2 code objects: a bytecode cache is a separate
  optimisation (ADR 0014). *Adopted later by ADR 0079*: tools and IPython need the tag.
