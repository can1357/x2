# `capi/`: x2's CPython 3.15 C API headers, tests and build support

The runtime side lives in `crates/capi` (contract: `docs/contracts/capi.md`); this directory
holds what C code compiles against and the tools that keep it reproducible.

| Path | What |
|---|---|
| `include/` | CPython 3.15.2's `Include/` (public + `cpython/`, no `internal/`) with `PATCHES` applied, plus x2's own `pyconfig.h` |
| `PATCHES` | unified diff from the pristine headers to `include/` (ADR 0055) |
| `exports.txt`, `exports.darwin`, `exports.dynlist` | generated C API symbol lists (ADR 0057) |
| `tools/sync.py` | rebuilds or checks `include/` from the oracle's headers and `PATCHES` |
| `tools/exports.py` | generates the symbol lists and `crates/capi/src/exports.rs`; verifies a binary |
| `tools/test.py` | builds and runs the C test extensions under x2 and the oracle |
| `tests/` | C test extensions `t_*.c`, their scripts `run_t_*.py`, the export spike |
| `modules/` | CPython 3.15.2's C sources of stdlib modules x2 builds through the C API (`_ssl`, ...), `shim/` replacements for their `pycore_*.h`, `PATCHES` (ADR 0082) |
| `tools/modules.py` | renumbers (`#line`) and records `modules/PATCHES` against a CPython source tree |

## Commands

```
cargo x capi-sync            # rebuild include/ from the oracle + PATCHES, regenerate exports
cargo x capi-sync --record   # after editing include/: rewrite PATCHES from the tree
cargo x capi-sync --check    # include/, PATCHES and the export lists are current (gate)
cargo x capi-test [NAME ...] [--gc-stress] [--gc-verify] [--driver match|threaded] [--keep-going]
```

The tools run under the pinned oracle (`corpus/ORACLE`, CPython 3.15.2), whose
`sysconfig.get_path("include")` is the pristine header tree. Without cargo:
`python3.15 capi/tools/test.py --oracle-only` validates new tests against CPython alone,
`--build-only` compiles both variants.

## Headers

- Only the oracle's 3.15.2 headers are accepted (`sync.py` checks `PY_VERSION`). To change a
  header: edit it in `include/`, run `capi-sync --record`, commit `PATCHES` with it. Notes
  (`# …` lines) before a file's diff in `PATCHES` are kept.
- What the patches do (details per file in `PATCHES`):
  - `object.h`: `#error` for the full free-threaded ABI and for 32-bit targets.
    `Py_TARGET_ABI3T` selects opaque `PyObject`, so the free-threaded layout check and mirror
    helpers do not apply.
    For non-opaque objects, `Py_SIZE`/`Py_SET_SIZE` call the exported functions when the mirror head's
    `_Py_X2_LIVE_SIZE_FLAG` is set (`_PyX2_HeadFlags`: the u16 at `op - 6`, never read on
    statically allocated objects).
  - Opaque structs (`PyListObject`, `PyBytesObject`, `PyByteArrayObject`, `PyDictObject`,
    `PySetObject`, `PyUnicodeObject` family, `PyLongObject`, `PyCellObject`, `PyMethodObject`,
    `PyFunctionObject`, exceptions, `PyWeakReference`, `PyMemoryViewObject`): sizes unchanged,
    fields renamed `_x2_*`; their macros call `_PyX2_*` helpers or public functions.
  - `PyTupleObject` keeps `ob_size`/`ob_item` (mirrors materialize items); `ob_hash` is renamed
    and `PyTuple_SET_ITEM` calls `_PyX2_TupleSetItem`.
  - `PyFloatObject`, `PyComplexObject`, `PyTypeObject`, `PyCFunctionObject`, descriptors,
    `PySliceObject`, `datetime.h` are unchanged.
- `pyconfig.h` is x2's: LP64 macOS/Linux on arm64/x86-64, `X2_CAPI 1`,
  `X2_VERSION "0.1.0"`, `X2_VERSION_HEX`, and, unless the build defines them,
  `CYTHON_LIMITED_API 1` (Cython's code paths that use only the API, not CPython internals) and
  `CYTHON_USE_FREELISTS 0` (Cython's freelists recycle deallocated objects behind the runtime).

## Test extensions

`tests/<name>.c` is module `<name>`; `tests/run_<name>.py` imports it (and the modules its
`# modules:` header line names) from the directory given as `argv[1]`. `test.py` compiles each
module twice with `cc -std=c11 -O1 -g -fPIC -Wall -Wextra -Werror` (macOS
`-bundle -undefined dynamic_lookup`, Linux `-shared`):

- against `include/` → `target/capi-tests/x2/<name>.x2-315-<multiarch>.so`,
- against the oracle's headers → `target/capi-tests/cpython/<name>.cpython-315-<multiarch>.so`,

runs the script under x2 and under the oracle (`PYTHONHASHSEED=0`) and requires identical
stdout, exit status and last stderr line. Coverage (M1): every `METH_*` calling convention,
argument parsing and building, static types with number/sequence/mapping/compare/hash/iter/
call/getattro/members/getset slots, heap types from specs with module state and managed dicts,
Python subclasses of C types and C subclasses of `float`/`tuple`/`dict`, errors, capsules,
single-phase/multi-phase/PEP 793 modules, borrowed references, weak references, finalizers,
the buffer protocol.

`python3.15 capi/tools/test.py t_numbers` also compiles `tests/t_numbers_stock.c` once per
invocation against pristine CPython 3.15.2 headers and links the object into both test modules.
Its int fields, stock compact inlines and raw C builders run on both interpreters, alongside
`t_numbers.c`'s source-header helper checks. The module names and loader policy are unchanged.

### Stable-ABI tests

`tests/abi3/<name>.c` (which defines `Py_LIMITED_API` itself) with `tests/abi3/run_<name>.py`:
each module is compiled once, against the oracle's headers, to
`target/capi-tests/abi3/<name>.abi3.so`, and both interpreters load that same binary, as they
load `abi3` wheels built for CPython (ADR 0078). Results print on their own `capi-test (abi3)`
line. A script with a `# x2-only: <reason>` header line checks x2 behaviour CPython does not
share (the refusal of version-specific binaries under a stable-ABI name): it runs under x2 only
and must exit 0.

### Cython tests

`tests/cython/<name>.pyx` with `tests/cython/run_<name>.py`: the host Cython (`--cython CMD`,
`$CYTHON`, `cython` on `PATH`, or the oracle's own `Cython` module) translates each module once;
the C is compiled against `include/` (Cython's limited-API mode, selected by `pyconfig.h`) and
against the oracle's headers with `-DCYTHON_LIMITED_API=1 -DCYTHON_USE_FREELISTS=0`, so x2 and
CPython run the same generated code. Results print on their own `capi-test (cython)` line;
without Cython they are reported as skipped (`--no-cython` skips them explicitly). Example:
`CYTHON=/path/to/venv/bin/cython cargo x capi-test`.

## numpy

`tools/build_numpy.sh [X2 [WORKDIR]]` builds numpy from source against `include/` and compares
`tests/numpy/smoke.py` under x2 with the host Python and the PyPI wheel. `tests/numpy/gate12.txt`
lists the numpy test modules that must pass as under CPython (`cargo x gate 12`).

## Symbol export

Extensions resolve `Py*` symbols in the `x2` executable (ADR 0057):

1. every C API symbol is a `#[unsafe(no_mangle)] pub` item in a module of `crates/capi`
   reachable from the crate root;
2. `cargo x capi-sync` regenerates `exports.*` and `crates/capi/src/exports.rs` (`KEEP`, the
   address of every symbol, referenced by `x2`, so fat LTO and dead stripping keep them);
3. `-Zexport-executable-symbols` (`.cargo/config.toml`, and the gate's `RUSTFLAGS`) keeps them
   external; `crates/cli/build.rs` restricts the dynamic symbol table to `exports.darwin`
   (`-exported_symbols_list`) or `exports.dynlist` (`--dynamic-list`);
4. `cargo x capi-test` runs `exports.py --verify target/release/x2` first.

`tests/export_spike/run.sh` checks the mechanism in a standalone workspace with x2's release
profile and prints, for each variant (no flag, `-export_dynamic` only, `-Z…` alone, `-Z…` with
the export list, `-Z…` with `-export_dynamic`, cdylib fallback), how many of its 10 symbols
are exported and whether a dlopened extension calling all of them runs.

## Loading and `sysconfig`

`crates/capi/src/dynload.rs` implements `_imp.create_dynamic`/`exec_dynamic`/
`extension_suffixes`: `.x2-315-<multiarch>.so` (built against `include/`) and the stable ABI's
`.abi3-<multiarch>.so`/`.abi3.so` (built for CPython with `Py_LIMITED_API`) load; CPython's
`.cpython-315-*.so` and `.abi3t*.so` binaries are refused with an `ImportError` naming their
ABI, and a stable-ABI module whose `Py_mod_abi` slot does not declare the stable ABI is refused
when it is created (ADRs 0056, 0078). Every stable-ABI symbol of a macOS/Linux GIL build is
exported (`tests/abi3/stable_abi.txt`).
`crates/capi/src/sysconfig.rs` is the `_sysconfigdata_*` module build backends read
(`EXT_SUFFIX`, `SOABI`, `INCLUDEPY` = this directory's `include/`, `LDSHARED`, …).
`tools/build_numpy.sh` builds numpy from source with them.
