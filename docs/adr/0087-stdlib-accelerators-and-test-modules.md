# 0087 — `_symtable`, `_sysconfig`, `_datetime` parsing, the C accelerators and test modules

## Context

`TODO.md` §5 listed modules the oracle has and x2 did not: `_symtable` (so `symtable` failed
to import), `_sysconfig`, the accelerators `_decimal`, `_elementtree`, `_zoneinfo`, `_asyncio`,
the CPython test modules `xxsubtype`, `_testinternalcapi`, `_xxtestfuzz`, and the messages of
the C `_datetime` (x2's `_datetime` re-exports `_pydatetime`, whose `fromisoformat` accepts and
words errors differently). Each needed one of three routes: a Rust module over x2's own
machinery, CPython's C file built against x2's C API (ADR 0082), or a recorded refusal.

## Decision

- **`_symtable` is Rust over x2's front end** (`stdlib/symtable.rs`). The front end's symbol
  table already mirrors `pycore_symtable.h` (flags, scopes, children, varnames; the `sym` dump
  is compared with the oracle). `symtable(source, filename, startstr, *, module=None)` decodes
  and parses as `compile()` does (parser warnings attributed to `module`), runs
  `frontend::symtable::build` and converts every scope into a `symtable entry` object with
  CPython's members; a symbol's value is `flags | scope << SCOPE_OFF`. `id` is the entry
  object's identity (CPython uses the address of the AST node). Future-statement and
  symbol-table errors are raised like CPython's `SET_ERROR_LOCATION`: `args == (msg,)`, the
  location set as attributes with UTF-8 byte offsets, `text` read from the named file. The
  front end's symbol-table messages were changed to CPython's wording (names included, one
  message per case), which `compile()` shows too.
- **`_sysconfig` is Rust** (`stdlib/sysconfig.rs`): `config_vars()` is
  `{'Py_GIL_DISABLED': 0, 'Py_DEBUG': 0}`, the POSIX module.
- **`_datetime.fromisoformat` is a Rust port of the C parser** (`stdlib/datetime.rs`):
  `parse_isoformat_date`, `parse_hh_mm_ss_ff`, `parse_isoformat_time`,
  `_find_isoformat_datetime_separator` and `_sanitize_isoformat_str` over the UTF-8 bytes with
  C's NUL-terminated reads, installed as `date`, `time` and `datetime.fromisoformat` on the
  `_pydatetime` classes; values are built by calling the class, so range errors come from the
  constructors, whose messages already match. The `_pydatetime` classes are also marked
  immutable, as CPython's static types are (`datetime.date.x = 1` raises).
- **`_decimal`, `_elementtree`, `xxsubtype` and `_xxtestfuzz` are CPython's C files** built by
  `crates/vm/build_cext.rs` (ADR 0082), patched where noted in `capi/modules/PATCHES`:
  - `_decimal` links the system libmpdec 2.5+ (Homebrew's `mpdecimal`, CPython's
    `--with-system-libmpdec` default) and otherwise compiles the libmpdec CPython bundles
    (`capi/modules/_decimal/libmpdec`, with CPython's `LIBMPDEC_CFLAGS`), so the module exists
    on every target. It reaches `int`/`float` operations through the abstract API and the base
    types' own methods, because x2's static `PyLong_Type`/`PyFloat_Type` carry no
    `tp_methods`; `signaldict_richcompare` reads the flags pointer of its other operand only
    when that is a signal dict.
  - `_elementtree` links the expat CPython bundles (`capi/modules/expat`, 2.9.0, the oracle's
    version) and fills the `PyExpat_CAPI` table itself as `pyexpat.c` does, since x2's
    `pyexpat` is native code over its own XML engine and exports no capsule.
  - `_xxtestfuzz` compiles `LLVMFuzzerInitialize` (an embedding entry point the module never
    calls; x2 has no `PyConfig` API) only for a standalone fuzzer.
  - The internal headers they include are minimal shims in `capi/modules/shim/`.
- **`_zoneinfo` is not shipped** (superseded by ADR 0110: it is now CPython's C). Its `ZoneInfo` is a C type whose base is the datetime C API's
  `tzinfo`; in x2 that is the Python class `_pydatetime.tzinfo`, and a C type over a Python
  class gets an x2 instance layout that cannot hold the C struct (`tp_alloc` goes through
  `object.__new__`). `zoneinfo` uses its pure-Python `ZoneInfo`.
- **`_asyncio` is not shipped** (superseded by ADR 0111: a Rust port). `_asynciomodule.c` keeps the running loop and task in
  CPython's per-thread state (`_PyThreadStateImpl`), links tasks into per-thread and
  per-interpreter lists for `all_tasks` and remote debugging, and uses freelists and generator
  internals; through x2's C API its futures would also pay the per-object costs measured below.
  `asyncio` uses its pure-Python tasks and futures.
- **`_testinternalcapi` is dropped from the import probe**: it tests CPython's own frames, code
  objects, specializer, JIT and allocator.

## Consequences

- `import symtable` works and prints the oracle's tables; `compile()` reports symbol-table
  errors with CPython's messages, but still with a full location tuple in `args` (CPython's
  `args` is `(msg,)` there).
- The `immutable type` message names the class without its module (`'tzinfo'`, CPython
  `'datetime.tzinfo'`), because the classes are heap types.
- `__libmpdec_version__` is the linked library's (4.0.1 from Homebrew, 2.5.1 bundled), not the
  oracle's 4.0.0. `test_decimal` passes except three: ternary `pow(int, int, Decimal)` (x2 does
  not try the third operand's `nb_power`), `test_signaldict_repr` (needs the context freed at
  `del`), `test_threading` (no threads). On x2-w3, C `_decimal` against `_pydecimal`: pi to
  9–400 digits 0.05 s vs 0.6 s, a telco loop 1.1 s vs 2.1 s (oracle C 0.015 s / 0.076 s).
- `test_xml_etree_c` passes except four tests that need refcount-time finalization
  (`test_cyclic_gc`, three `ResourceWarning` tests). The C `ElementTree` is slower on x2 than the
  pure one (parse 0.27 s vs 0.23 s, iterate and serialize 0.23 s vs 0.17 s; oracle C 0.044 s),
  because each live C object costs the collector a mirror and a finalizer; it is kept for
  expat-exact parsing.
- The C accelerators' speed on x2 is bounded by the C API's per-object cost (allocating the
  x2 side of each new C object, queueing dead finalizable objects at every minor collection).
