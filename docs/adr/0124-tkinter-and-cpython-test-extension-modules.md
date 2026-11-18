# 0124 — `_tkinter`, `_testmultiphase` and `_testsinglephase` from CPython's C; no `_testinternalcapi`

## Context

`TODO.md` §5 listed `_tkinter` (so `tkinter`, `turtle` and `idlelib` could not import) and the
test-only `_testmultiphase` and `_testinternalcapi`. ADR 0082 builds CPython's C stdlib modules
from vendored sources against x2's C API; ADR 0087 dropped `_testinternalcapi` from the import
probe. Two facts shaped the decision:

1. Tcl/Tk is an external library, like OpenSSL. The oracle (python-build-standalone) bundles
   `libtcl9.0`/`libtcl9tk9.0` without headers; macOS ships Tcl/Tk 8.5.9 (too old: `_tkinter.c`
   requires 8.5.12); Homebrew's `tcl-tk` (9.1.0) and Fedora's `tcl-devel`/`tk-devel` (9.0.2)
   provide headers and `pkg-config` files.
2. The oracle installs carry `_tkinter.cpython-315-<multiarch>.so` in the standard library's
   `lib-dynload`, which `sys.path` listed before x2's extension directory: the finder met the
   CPython binary first and refused it (ADR 0056), so x2's own `_tkinter` was never reached.

## Decision

- **`_tkinter` is CPython's C, unmodified** (`capi/modules/_tkinter.c`, `tkappinit.c`,
  `tkinter.h`, `clinic/_tkinter.c.h`; no entry in `capi/modules/PATCHES`). `build_cext.rs` finds
  Tcl/Tk as CPython's `configure` does: `TCLTK_CFLAGS`/`TCLTK_LIBS` when either is set, else the
  first of configure's `pkg-config` queries that answers (`tcl >= 8.5.12 tk >= 8.5.12`,
  `tcl8.6 tk8.6`, …), accepted when configure's version check and a program calling `Tcl_Init`
  and `Tk_Init` compile and link for the target; configure's
  `-Wno-strict-prototypes -DWITH_APPINIT=1` are added. Without Tcl/Tk the module is skipped with
  a cargo warning and `import tkinter` raises `ImportError` as on a CPython built without it.
- **Shims**: `pycore_long.h` gains `_PyLong_IsNegative`, `_PyLong_IsZero` (over
  `PyLong_GetSign`) and `_PyLong_Format` (over `PyNumber_ToBase`) and includes `<stdbool.h>`
  (CPython's reaches it through `pycore_runtime.h`); `pycore_unicodeobject.h` provides
  `_PyUnicode_AsUTF8String(obj, errors)` over `PyUnicode_AsEncodedString`. Every C API function
  the module links was already exported.
- **`sys.path` lists x2's extension directory before the standard library's `lib-dynload`**
  (`vm::program::search_path`), so x2's build of a module wins over a CPython binary of the
  same name. The CPython binaries there stay reachable for every other name and are still
  refused with ADR 0056's message.
- **Threads**: Tcl is built threaded; `_tkinter` releases the GIL around every Tcl call and
  while it waits in Tcl's event loop (`ENTER_TCL`/`LEAVE_TCL` over `PyEval_SaveThread`), and
  reacquires it in callbacks. A call from another thread is refused outside `mainloop`
  ("Calling Tcl from different apartment") or marshalled to the interpreter's thread inside it,
  as on CPython. No x2 change was needed (`docs/threads-status.md`: the C API's
  `PyEval_SaveThread` really releases the GIL since slice S3).
- **`_testmultiphase` and `_testsinglephase` are CPython's C, unmodified**, always built (CPython
  builds them unless `--disable-test-modules`). `pycore_namespace.h` provides
  `_PyNamespace_New` over `types.SimpleNamespace`.
- **`_testinternalcapi` stays absent.** Its 105 functions and 12 constants probe CPython's own
  structures: interpreter frames and code-object internals, the specializer and its thresholds,
  tier-2 executors and the JIT, the bytecode compiler's instruction sequences and CFG, the HAMT,
  dict keys versions and inline values, `PyGC_Head` sizes, the eval-frame hook, perf maps,
  thread-local bytecode, stack unwinding by frame pointers, CPython's `_Py_hashtable`,
  `_Py_normpath`, `_Py_EncodeLocaleEx` and `_PyTime` rounding helpers. None of these is x2's
  machinery, and CPython's tests gate on the module's presence (`_testinternalcapi is None`,
  `import_helper.import_module`), not on attributes: a partial module would turn the guarded
  skips of `test.support.check_sizeof`, `test_sys`, `test_code`, `test_compile`, `test_dis`,
  `test_monitoring`, `test_call`, `test_gc`, `test_time`, `test_codecs` and others into
  `AttributeError`s. `test_class` and `test_with` import one name each at module level
  (`has_inline_values`, CPython's inline-values layout; `SelfInterruptingContextManager`, which
  writes `tstate->async_exc` and the eval breaker) and remain unrunnable as before.

## Consequences

- `import tkinter`, `turtle` and `idlelib` work where the build found Tcl/Tk (the development
  Mac: Homebrew `tcl-tk` 9.1.0; the Linux build box: Fedora `tcl-devel`/`tk-devel` 9.0.2).
  `tkinter.TclVersion` and `info patchlevel` are the linked library's, not the oracle's 9.0.
- A copied `x2` needs the Tcl/Tk shared libraries it was linked against at run time.
- Corpus tests of `_tkinter` (`corpus/t6/tkinter_mod/`) carry the library feature
  `tcl-oracle-major` (`corpus/tools/run.py`): they run where x2 imports `tkinter` and its Tcl
  has the oracle's major version (Tcl 8 counts a non-BMP character as two), else they are
  reported as skips.
- The `test_import`/`test_importlib` tests that load `_testmultiphase` and `_testsinglephase` now
  run; their failures are x2's (`docs/cpython-tests-status.md`, TkWork section).
- `docs/cpython-tests-status.md` and `docs/accelerators-status.md` have the measurements.
