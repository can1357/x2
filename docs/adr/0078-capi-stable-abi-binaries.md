# 0078 — Stable-ABI (`abi3`) binaries built for CPython load on x2

## Context

ADR 0056 loads only `.x2-315-<multiarch>.so`; the stable-ABI suffixes were to join "once the
runtime checks a module's `Py_mod_abi` slot". Many packages ship only `abi3` wheels: psutil 7.2.2
(`cp36-abi3`, which IPython 9.18 imports for its terminal-image check), bcrypt, nh3 and
safetensors (PyO3, `cp39`/`cp38`/`cp310-abi3`). They are compiled against **CPython's own**
headers with `Py_LIMITED_API`, so they see none of x2's header patches. What such a binary
compiles into its code:

- The limited API never includes `cpython/*.h`, where every opaque-struct patch of ADR 0055
  lives. The structs it does see have the same layout in `capi/include` and in CPython (sizes
  compared by ADR 0055): `PyObject` (refcount word at 0: `ob_refcnt` u32, `ob_overflow` u16,
  `ob_flags` u16; `ob_type` at 8), `PyVarObject` (`ob_size` at 16), `PyModuleDef_Base`,
  `PyModuleDef`, `PyModuleDef_Slot`, `PyType_Spec`/`PyType_Slot`, `PyMethodDef`,
  `PyMemberDef`, `PyGetSetDef`, `Py_buffer`, `PyABIInfo`, `PySlot`.
- Inline header code: `Py_INCREF`/`Py_DECREF` below limited API 3.12 (headers ≤ 3.11 do
  whole-word `++`/`--` and call `_Py_Dealloc` at 0; 3.12+ headers test immortality on the low
  32 bits); `Py_TYPE` below 3.14; `Py_SIZE`/`Py_SET_SIZE` below 3.15 read and write `ob_size`
  directly. x2's own `object.h` routes `Py_SIZE` of `LIVE_SIZE` mirrors (lists, bytearrays)
  through a function (ADR 0055); CPython's does not, and a list mirror's `ob_size` was only set
  when the mirror was created.
- `PyModuleDef_HEAD_INIT` of headers ≤ 3.13 writes a refcount word of 1 (≤ 3.11) or
  `UINT_MAX` (3.12, 3.13) without `_Py_STATICALLY_ALLOCATED_FLAG`, the bit x2 uses to tell a
  headless static object from a runtime-allocated one with a mirror head (`docs/contracts/capi.md`
  §4.1).
- x2 keeps `ob_overflow` and `ob_flags` of runtime-allocated objects zero, so whole-word
  arithmetic on them equals the 32-bit count; static and immortal objects carry counts of at
  least `3 << 30`, which neither old `Py_DECREF` brings to zero.
- With `RTLD_NOW`, one unresolved symbol fails `dlopen`; x2 did not export 50 symbols of
  CPython 3.15.2's stable ABI (`Misc/stable_abi.toml`): 45 functions, mostly deprecated or
  legacy entry points (`PyFile_WriteString`, `PyObject_AsReadBuffer`, `Py_GetPath`,
  `PyEval_AcquireLock`, `_Py_CheckRecursiveCall`, `_PyState_AddModule`, `Py_Main`, ...),
  `_Py_SwappedOp`, and four globals (`Py_UTF8Mode`, `Py_FileSystemDefaultEncoding`, ...) that
  `crates/capi` defined but the stale generated export list left out.

## Decision

1. **Suffixes.** `_imp.extension_suffixes()` and `importlib.machinery.EXTENSION_SUFFIXES` are
   `['.x2-315-<multiarch>.so', '.abi3-<multiarch>.so', '.abi3.so']`: CPython's order without
   the suffixes x2 refuses. The free-threaded stable ABI (`.abi3t-<multiarch>.so`,
   `.abi3t.so`) joins `.cpython-315-<multiarch>.so`/`.cpython-315t-<multiarch>.so` in the group
   the file finder matches after the source loaders and `_imp.create_dynamic` refuses before
   `dlopen`: `ImportError("<path>: cannot load extension module <name> built for the
   unsupported ABI '<tag>': x2 loads only extension modules built against its own headers
   (x2-315-<multiarch>) or for the stable ABI (abi3), see
   importlib.machinery.EXTENSION_SUFFIXES; build the package from source with x2", name=,
   path=)`. An untagged `.so` is still never loaded.
2. **The `Py_mod_abi` check.** A stable-ABI file is trusted by its name, as CPython trusts it,
   unless its module declares its ABI: a multi-phase or PEP 793 module from an `.abi3*.so` file
   whose `Py_mod_abi` slot has `abiinfo_major_version != 0` and lacks `PyABIInfo_STABLE` (a
   version-specific binary, built against CPython's own layouts or x2's, under a stable-ABI
   name) is refused when the module is created, before `Py_mod_create`/`Py_mod_exec` run:
   `ImportError("<name>: Py_mod_abi does not declare the stable ABI (PyABIInfo_STABLE) in a
   stable-ABI (abi3) file: x2 loads version-specific extension modules only when they are
   built against its own headers (x2-315-<multiarch>)")`. CPython loads such a file. The
   other `PyABIInfo_Check` rules apply to every module, as in CPython.
3. **Definitions without the static flag.** `PyModuleDef_Init` (which `PyModule_Create2` and
   `PyModule_FromDefAndSpec2` call) gives a definition whose header lacks
   `_Py_STATICALLY_ALLOCATED_FLAG` the header `PyModuleDef_HEAD_INIT` writes since 3.14
   (`_Py_STATIC_IMMORTAL_INITIAL_REFCNT`), so no runtime path reads a mirror head before it.
4. **List sizes for inline `Py_SIZE`.** A list mirror's `ob_size` is its length at every
   hand-out to C (the kind's `refresh`) and after every C API call that changes the length
   (`PyList_Append`, `PyList_Insert`, `PyList_SetSlice`, `PyList_Extend`, `PyList_Clear`,
   `Py_SET_SIZE`), as bytearray mirrors already were.
5. **Every stable-ABI symbol is exported** except the `MS_WINDOWS`, `USE_STACKCHECK` and
   `Py_REF_DEBUG` items, which CPython's macOS and Linux builds lack as well. The legacy
   functions follow CPython 3.15.2; `Py_Main` and `Py_BytesMain` are fatal errors (x2 cannot
   start a second main program inside its running interpreter; ADR 0071 rule 4 is amended).
6. **`sysconfig`.** `EXT_SUFFIX` and `SOABI` stay x2's (ADR 0056); `SOABI_PLATFORM` (the
   multiarch tag) names the tagged stable-ABI suffix as in CPython; `ABI_THREAD = ''` and
   `ALT_SOABI = 0` are CPython's GIL-build values.
7. **Installer tags (Nov 17, decided with Main; superseded by ADR 0175, which adjusts every
   `packaging.tags` module x2 imports instead of patching pip, and adds `cp315-abi3`).**
   x2 runs CPython's standard library in
   place, so the pip wheel `ensurepip` bundles is the oracle's file. Stock pip's
   `get_supported()` uses its vendored `generic_tags()` for x2, not `sys_tags()`; only
   the CPython branch offers `abi3` tags. `tools/build_pip_wheel.py` regenerates that wheel
   into `target/wheels` with one patch to `pip/_vendor/packaging/tags.py:generic_tags`:
   for the running x2 (`sys.implementation.name == 'x2'`, interpreter `x2315`) it yields
   `cp314-abi3-<platform>` … `cp32-abi3-<platform>` between `x2315-x2_315_<multiarch>` and
   `x2315-none`, the place `cpython_tags` gives them; never `abi3t`, and not `cp315-abi3`:
   wheels tagged `cp315-abi3.abi3t` ship only `.abi3t.so` binaries (cryptography 50.0.2),
   which were refused at this decision. ADR 0123 subsequently admitted `.abi3t` files,
   but the newer wheel family is not installer-qualified; pip still takes the `cp311-abi3`
   wheel. The RECORD entry is
   rehashed. The script accepts only the reviewed oracle bundles, pip 26.2.2 on macOS
   (vendored packaging 26.2) and pip 26.3 on Linux (vendored packaging 26.3), and checks
   that the patch matches exactly once before writing. x2's `_sysconfigdata` sets
   `WHEEL_PKG_DIR` (CPython's distribution hook, which `ensurepip` prefers over `_bundled`)
   to `target/wheels` only when a `pip-*.whl` is there,
   so `x2 -m venv` installs the patched pip, and stock pip otherwise. No binary is committed.
   Open: the upstream route, a `packaging` change letting a non-CPython interpreter declare
   that it loads CPython's stable ABI (for example through `sys.implementation`), without
   which `pip install -U pip` inside an x2 venv drops the `abi3` tags again. ADR 0175
   replaces the patched wheel and the `WHEEL_PKG_DIR` setting.

## Consequences

`abi3` wheels built for CPython import and run on x2: psutil 7.2.2 (C), bcrypt 5.0.0, nh3
0.3.8, safetensors 0.8.0 and tokenizers 0.23.3 (PyO3) and pyzmq 27.3.0 (Cython's limited API)
give the oracle's results; tokenizers' `train_from_iterator` calls Python from a Rust worker
thread and stops with ADR 0071's fatal `PyGILState_Ensure` error. Stock installers running on
x2 do not pick `abi3` wheels: `packaging.tags.sys_tags()` offers `abi3` only to CPython
(interpreter name `cp`) and gives x2 `x2315-x2_315_<multiarch>` and `py3-none` tags; x2
adds `cp3X-abi3` tags to every `packaging.tags` module it imports (ADR 0175, replacing
decision 7's patched pip), so stock pip picks them, and the 13-wheel suite
`capi/tests/abi3wheels/run.sh` installs them with it. Binaries named for the
free-threaded stable ABI (cryptography 50's `_rust.abi3t.so`) or for CPython's version-specific
ABI (cffi's `_cffi_backend.cpython-315-darwin.so`, which cryptography 46's `abi3` binary needs)
are still refused by name.

Remaining differences for stable-ABI binaries: `Py_SIZE` compiled inline (limited API below
3.15) on a list or bytearray reads the length of the last hand-out or C API change, so a change
Python code makes while C keeps the pointer (during a callback) is seen at the next crossing;
an inline `Py_SET_SIZE` on a list mirror does not resize the x2 list. A version-specific binary
named `.abi3.so` that declares no `Py_mod_abi` slot (every single-phase module and every
pre-3.15 binary) loads as on CPython and may crash, as a misnamed binary may on CPython.

## Evidence

CPython 3.15.2 on macOS: `EXTENSION_SUFFIXES == ['.cpython-315-darwin.so', '.abi3-darwin.so',
'.abi3.so', '.abi3t-darwin.so', '.abi3t.so', '.so']`, `sysconfig` `SOABI_PLATFORM == 'darwin'`,
`ABI_THREAD == ''`, `ALT_SOABI == 0`; `PyABIInfo_Check` and `module_from_slots_and_spec`
(`Python/modsupport.c`, `Objects/moduleobject.c`) do not compare the file name with the slot.
Before this change, the binaries of the six wheels above renamed to `.x2-315-darwin.so` already
gave the oracle's output; `capi/tests/abi3/` (modules built once against the oracle's headers,
loaded by both interpreters: limited API 3.6 single-phase with a ≤ 3.11 definition header and
whole-word reference counting, limited API 3.11 multi-phase with heap and variable-size types
and a 3.12 definition header, limited API 3.15 PEP 793 with `Py_mod_abi`) showed stale inline
`Py_SIZE` of lists (`(0, 0, 0, 0, 5, 0, 0)` for CPython's `(2, 3, 2, 5, 5, 5, 0)`) and nothing
else.

## Addendum (Nov 18): `abi3t` loads (ADR 0123)

The free-threading-agnostic stable ABI never reads an object layout (opaque `PyObject`), and
CPython's default build loads it: `.abi3t-<multiarch>.so` and `.abi3t.so` moved from the refused
group of decision 1 to `EXTENSION_SUFFIXES`, after the `abi3` suffixes, and are checked as
stable-ABI files (decision 2). Decision 7's installer patch still offers `abi3` tags only.
