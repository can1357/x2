# 0165 — x2 ships its own `json` package and `linecache` module

## Context

x2 ran CPython 3.15.2's `Lib/json/*.py` from the pinned standard library over its native
`_json` (ADR 0028: the standard library is the oracle's directory, nothing of x2's own).
Two costs of that package are not in `_json`:

- `import json` imports `re` only to compile seven module-level patterns
  (`WHITESPACE`, `STRINGCHUNK`, `HEXDIGITS`, `NUMBER_RE`, `ESCAPE`, `ESCAPE_ASCII`, `HAS_UTF8`)
  that the accelerated paths never use except for the two whitespace matches of
  `JSONDecoder.decode`. `re` and what it imports (`enum`, `functools`, `collections`,
  `re._compiler`, …) are 10.9–14.1 ms of the 14.2–18.7 ms `import json` takes on the build box
  (`-X importtime`, code cache warm), and 6.7 of 7.7 ms on the arm64 Mac.
- `json.loads(s)` runs three Python frames (`loads` → `decode` → `raw_decode`), two
  regular-expression matches with their `Match` objects, a keyword call, a `try` and two
  tuple unpacks around the native scanner: 3.0 ms of the 15.2 ms that 5,000 `loads` of a
  2.4 kB document take with the collector off (Mac), independent of the document.

Neither can be removed without changing the package's source, and x2 had no place for
Python source of its own.

`linecache` has the same kind of cost. Showing one warning or one traceback line calls
`linecache.updatecache`, which opens the source with `tokenize.open`, and `import tokenize`
brings in `re`, `enum`, `functools`, `collections`, `io` and `token`: 13.6 ms and 72 M of the
723 M instructions of PLB's json-serde on the build box, whose only warning is
`codecs.open`'s `DeprecationWarning`. CPython pays the same for the first warning it shows.

## Decision

**Sources.** `lib/json/` holds x2's `json` package: CPython 3.15.2's six files
(`__init__.py`, `__main__.py`, `decoder.py`, `encoder.py`, `scanner.py`, `tool.py`) with these
changes, each marked in the file's header comment:

- `decoder.py`, `scanner.py`, `encoder.py` do not import `re`. The pattern globals (and
  `json.decoder.FLAGS`) are made by a module `__getattr__` on first access, and by the
  pure-Python functions that use them (`py_scanstring`, `JSONObject`, `JSONArray`,
  `py_make_scanner`, `py_encode_basestring`, `py_encode_basestring_ascii`) on first call.
- `JSONDecoder.decode(s)` calls `_json.decode(self, s, raw_decode)`. It decodes natively
  (whitespace, the scanner, whitespace, the `Extra data` and `Expecting value` errors) when
  `s` is a `str`, `type(self).raw_decode` is `JSONDecoder.raw_decode` with no instance attribute
  over it, the class has no `__getattribute__` of its own and `self.scan_once` is the instance's
  native scanner; otherwise it returns its third argument and `decode` runs CPython's body. A
  subclass or instance that overrides `raw_decode` or replaces `scan_once` is therefore still
  called, and a non-`str` argument still gets `re`'s `TypeError`.
- `__init__.py`, `__main__.py` and `tool.py` are CPython's, unchanged.

**Shipping.** The sources are compiled into the binary (`vm::import::owned`,
`include_str!`). The importer loads modules from files, and everything around it assumes that
(the source loader's `get_source`/`get_code`, the code cache, `__file__`, `linecache`,
tracebacks, `runpy` for `-m json.tool`). So on the first import of an owned package the
sources are written to `<user cache>/x2/lib/<16 hex digits>/json/…`, where `<user cache>` is
the code cache's (`$XDG_CACHE_HOME`, `~/Library/Caches` or `~/.cache`) and the digits are an
FNV-1a digest of every embedded path and text, computed at compile time, so binaries with
different sources never share a directory. Each file is written under a temporary name and
renamed into place (a file that exists is complete, concurrent first runs race harmlessly), and
the first owned import of every process checks that each file is there (one `stat` per file)
and writes the missing ones again, so a cache cleaner that removed some cannot break
`import json`. Directories no build modified for 30 days are removed when a new one is created.

**Finding.** The file finder of the standard-library directory looks for the top-level name
`json` in that directory instead of its own (`owned::overlay`, called from
`import::file_find_spec`). `json` therefore sits exactly where the standard library's did:
a `json.py` earlier on `sys.path` still shadows it, `sys.path` and `sys.meta_path` are
unchanged, and `json.__spec__` is an ordinary source-file spec. Submodules are found through
`json.__path__`. When the user cache cannot be written, or `X2_OWN_LIB=0` is set, the overlay
is skipped and the pinned standard library's `json` is imported; `_json` keeps CPython's whole
interface (`make_scanner`, `make_encoder`, `scanstring`, `encode_basestring*`), so that package
works unchanged.

**`linecache`.** `lib/linecache.py` is CPython 3.15.2's file with two lines changed and
helpers appended, so every line of CPython's code keeps its number (frames through
`linecache` print as CPython's): `updatecache` no longer imports `tokenize` and opens the
source with `_open_source`, which is `tokenize.open` over `_detect_encoding`, a port of
`tokenize.detect_encoding` that finds the PEP 263 cookie by scanning bytes instead of with two
regular expressions (`_cookie`), and needs only `_io` and `_codecs`. The encodings, the
normalised names, the BOM rules and the `SyntaxError` messages are `tokenize`'s; a differential
run over 300,000 generated first-two-line prefixes and every file of three standard-library
directories found no difference. CPython freezes `linecache`, and x2 names the code of a
module CPython freezes `<frozen NAME>` (ADR 0028): x2's own file for such a module is named
the same way (`owned::is_module_file` in `import::module_code_filename`).

**Adding a module.** List its files in `owned::SOURCES` and its name in `MODULES`
(`<name>/…` for a package, `<name>.py` for a module, or `<package>/<name>.py` for one
submodule of a package the standard library keeps, such as `multiprocessing.context` of ADR
0169: the finder of the standard library's package directory then looks in the matching
directory of x2's library for that one name). A top-level module the standard library lacks
(`_x2_tags` of ADR 0175) is listed the same way: the standard library root's finder looks
for it in x2's library before its own listing. Keep CPython's lines where they are
when the change allows it, and mark every change in the file.

## Deviations from CPython 3.15

- `json.__file__`, `linecache.__file__` and the code filenames of `json`'s functions name
  x2's library directory, and the line numbers of `json`'s functions differ from CPython's by
  the lines the lazy patterns added. `linecache`'s code is `<frozen linecache>` with CPython's
  line numbers.
- `linecache` has three private functions CPython's lacks (`_cookie`, `_detect_encoding`,
  `_open_source`), and reading a source file no longer puts `tokenize` into `sys.modules`. Code that reaches standard-library files through
  `os.path.dirname(linecache.__file__)` finds x2's library directory instead: two of the 36
  tests of CPython's `test_linecache` (`test_getline`, `test_clearcache`) read `abc.py` that
  way and fail for that reason alone.
- `json.decoder.WHITESPACE`, `STRINGCHUNK`, `HEXDIGITS`, `FLAGS`, `json.scanner.NUMBER_RE`,
  `json.encoder.ESCAPE`, `ESCAPE_ASCII` and `HAS_UTF8` are absent from the module `__dict__`
  (and `dir()`) until first accessed; attribute access and `from … import` see no difference.
  `import json` no longer puts `re` into `sys.modules`.
- The private parameters that defaulted to a compiled pattern's `match`
  (`JSONDecoder.decode(_w=)`, `JSONObject(_w=)`, `JSONArray(_w=)`, `py_scanstring(_m=)`,
  `_decode_uXXXX(_m=)`) default to `None`; passing one still works.
- `_json` has one more function than CPython's, `decode`.
- A hook that returns the function `JSONDecoder.raw_decode` itself as the whole document's
  value is called twice: that function is `_json.decode`'s "not handled" answer.
- A decoder keeps its 64 most recently decoded short keys (one-byte strings of at most 64
  characters) and gives equal keys of later documents the same string object; CPython shares
  keys within one document only. Within a document equal keys are still one object.
- A decode error's traceback has the frames `loads`, `decode`; CPython's has `raw_decode`
  below them for `Expecting value`. The exception, its `__context__` (the scanner's
  `StopIteration`) and `__suppress_context__` are the same.

## Evidence

CPython's `test.test_json` (237 tests, 3.15.2) passes on CPython itself with `lib/json` first
on `sys.path` (pure-Python and C paths), and on x2 with the overlay. `crates/builtins/tests/stdlib_json.rs`
compares the option matrix, the error messages and positions, the hooks, subclass overrides of
`decode`/`raw_decode`/`scan_once` and the lazily made patterns with values taken from the
oracle. Numbers are in the consequences.

## Consequences

- `import json` no longer imports `re`: see the step report for the box numbers.
- x2 now has sources of its own to keep in step with the pinned CPython version: on a new pin,
  diff the new `Lib/json` against the old and apply it to `lib/json`.
- With `-B` (or `sys.dont_write_bytecode`), the code cache does not store entries for x2's
  library (it does for the pinned standard library), so each start compiles `json` again.
- The first warning or traceback line shown no longer imports `tokenize` and its
  dependencies.

## Alternatives rejected

- **A directory in the checkout found through a compiled-in or executable-relative path.** A
  binary frozen for comparison would run whatever the tree holds later, and Cargo keeps a
  compiled-in path when a target directory is copied to another checkout (`program::BuildTree`).
- **An in-memory loader (CPython's `FrozenImporter`).** Needs a second loader with its own
  `get_source`/`get_code`, no code cache (2.5–3 ms to compile the package at every start on the
  box) and `<frozen json>` code without source lines.
- **A native `json` module.** `JSONEncoder`/`JSONDecoder` must stay ordinary Python classes
  (subclassing, `inspect.signature`, keyword errors), and the pure-Python fallbacks are part of
  the package.
- **`lazy import re` in the standard library's files.** They are the oracle's and are not
  edited (ADR 0028).
