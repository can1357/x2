# 0079 — `marshal` writes x2 code objects; `sys.implementation.cache_tag` is `x2-315`

## Context

ADR 0028 set `sys.implementation.cache_tag = None` because `marshal` could not write code
objects, and ADR 0033 kept it when x2 got its own code cache. CPython code relies on the tag
and on marshalled code:

- IPython's `%load_ext autoreload` calls `importlib.util.source_from_cache(module.__file__)` for
  every non-`.py` module (extension modules: psutil now loads as `abi3`, ADR 0078) and expects
  CPython's `ValueError`; with no tag importlib raises `NotImplementedError` and the extension
  fails to load.
- The pure-Python `profile -o` dumps statistics whose keys include a code object
  (`simulate_call`); `marshal.dump` rejected it.
- `py_compile`, `compileall`, `runpy.run_path` on a `.pyc`, `pkgutil.read_code`, `zipimport`
  of a `.pyc` member and importlib's `SourceLoader` used directly cannot produce or read
  bytecode.

## Decision

- **Marshal format.** Code objects get a type code CPython does not know, `'C'` (CPython's is
  `'c'`; x2 keeps refusing those with "cannot unmarshal CPython code objects"), then a kind
  byte:
  - `0`: an `i32` length and the code's unit as `compiler::cache::encode` writes it (`b"X2CO"`,
    the 64-bit format-and-opcode magic, the unit tree, ADR 0033). Loading decodes it with the
    verifying `compiler::cache::decode` (the bytes are untrusted) and builds the code with
    `vm::code::load`; any rejection is `ValueError: bad marshal data (invalid x2 code
    object)`.
  - `1`: a stand-in code object (`types.CodeType(...)` without x2 bytecode, ADR 0071): the
    tuple of the 18 `types.CodeType` fields it was built from, as an ordinary marshal object;
    loading calls `types.CodeType(*fields)`. Like a slice, the code is referenceable only once
    rebuilt.

  A code object is registered for `FLAG_REF` like any other value (version 3 and later), so
  `(code, code)` loads as one object, as on CPython. Every version writes code objects; code
  holding a slice constant needs version 5, as CPython's does (x2 folds the same subscript
  slices into constants). `allow_code=False` refuses code in both directions with CPython's
  messages.
- **Code object → unit** (`vm::code::to_unit`, `crates/vm/src/code/unit.rs`). A code object
  owns every table of its unit (canonical words, slot names, cells, site descriptors,
  exception, position and loop tables, live tops), so they are copied back. The constant pool
  is rebuilt in place, at the indices the instructions name: an entry used as `MAKE_FUNCTION`'s
  spec, `MATCH_CLASS`'s pattern, `BUILD_TEMPLATE`'s parts or a call site's keyword names gets
  that kind; any other entry is classified by its exact type (`None`, `...`, `bool`, `int`,
  `float`, `complex`, `str` with lone surrogates, `bytes`, tuples, frozensets and slices of
  earlier entries, nested code as a child unit, an intrinsic's object). An entry no
  `Constant` can hold makes the object unmarshallable (`ValueError: unmarshallable object`).
- **Tag.** `sys.implementation.cache_tag` is `'x2-315'` (`vm::source::CACHE_TAG`, also the
  stem of the code cache's `.x2-315.x2c` suffix). importlib's own path logic then works:
  `cache_from_source`/`source_from_cache`, `SourceLoader` reading and writing
  `__pycache__/<stem>.x2-315.pyc`, `py_compile`, `compileall`. A native spec's `cached` is
  `cache_from_source(origin)`, computed natively (`sys.flags.optimize`'s `.opt-N`,
  `sys.pycache_prefix`), no longer CPython's `.cpython-315.pyc` path.
- **Magic number.** `_imp.pyc_magic_number_token` (hence `importlib.util.MAGIC_NUMBER`, which
  importlib writes and checks) is x2's own (`vm::source::pyc_magic_number_token`): two
  little-endian bytes in `0x8000..0xC000`, folded from `compiler::cache::magic()`, then
  `\r\n`. CPython 3 uses `3000..3999`, CPython 2 values from 50428 up, so no CPython accepts an
  x2 `.pyc` and x2's importlib refuses every CPython `.pyc` (`ImportError: bad magic number`,
  which `SourceLoader` treats as absent and recompiles). A build with another code format or
  opcode table has another magic, so its files read as stale, not as unmarshal failures.
- **The native cache stays separate.** The native importer reads and writes only its `.x2c`
  entries (ADR 0033) and never importlib's `.pyc` files; importlib, `py_compile` and
  `compileall` use only `.pyc` files. Names never collide (`.x2c` is not a bytecode suffix,
  `x2-315` is not `cpython-315`). Unifying would put the native importer's fast path on the
  `.pyc` format: a 32-bit mtime and size key instead of the binary identity, nanosecond mtime,
  canonical path and compile options, and files any build sharing the magic may have written,
  so each load would have to run the verifier again, the cost ADR 0033 removed (most of a
  cached import's allocations).

## Evidence

Corpus tests, blessed against the oracle: `t6/marshal_mod/` (constants of every kind and every
version, functions with defaults, closures, generators, coroutines, async generators and
comprehensions, classes, `super`, `match` class patterns, `except*`, PEP 695 type parameters,
references and files, `allow_code`, truncated data; every `co_*` field and `co_positions()` of
each nested code object equal after a round trip), `t6/bytecode_files/` (`cache_from_source`
and `source_from_cache` paths and errors, `py_compile` timestamp and checked-hash files,
`SourcelessFileLoader`, `runpy.run_path` and `pkgutil.read_code` of a `.pyc`, a foreign magic
refused, `compileall` with `legacy`/`optimize`, `zipimport` of a `.pyc` member) and
`t6/profile_mod/` (`profile` dumping a code-object key, read back by `pstats`).
`tools/ipython/02-magics.in` runs `%load_ext autoreload` and `%autoreload 2` with psutil loaded.

## Consequences

- Marshalled code is x2-specific and build-specific (as CPython's is version-specific): its
  bytes differ from CPython's and from those of an x2 with other opcodes.
- `compileall` output does not speed up x2's imports (the native importer has its own
  cache); importing a module neither reads nor writes `.pyc` files.
- Deviations: the native finder does not import a sourceless legacy `foo.pyc` (`compileall -b`
  without the source) through `import`, though `SourcelessFileLoader`, `runpy.run_path` and
  `zipimport` load it; code whose constants `code.replace(co_consts=...)` set to objects no
  `Constant` holds (a list, a tuple of new objects) is unmarshallable where CPython writes it;
  a stand-in's names come back from its fields, not from compiled code.
- Two x2 builds with different opcode tables share a pyc magic with probability 1/16384; a
  stale `.pyc` of the other build then fails with `bad marshal data` instead of being
  recompiled, until it is deleted.

## Alternatives rejected

- CPython's `'c'` layout with x2's fields: CPython would misread the data instead of
  rejecting it.
- Keeping `cache_tag = None` and patching callers: IPython, setuptools and the standard library
  all assume a tag (`docs/design/capi-study.md`).
- Keeping each code object's unit (or its blob) for `marshal`: memory for every loaded code
  object, for a rare operation the tables already allow.
- One cache for both (see the Decision): slower imports or weaker staleness checks.
- A 32-bit hash as the magic: more stale-file protection, but every `.pyc` tool expects
  `\r\n` in bytes 2–3.
