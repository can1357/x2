# 0056 — Which extension binaries x2 loads

## Context

CPython loads `.cpython-315-<multiarch>.so`, `.abi3.so`, `.abi3t.so` and an untagged `.so`.
A version-specific CPython binary has CPython's struct layouts compiled in (ADR 0055) and
would crash x2; an untagged `.so` may be one.

## Decision

- `_imp.extension_suffixes()` and `importlib.machinery.EXTENSION_SUFFIXES` are
  `['.x2-315-<multiarch>.so']` (`SOABI = x2-315-<multiarch>`, `sysconfig` `EXT_SUFFIX`);
  stable-ABI suffixes join once the runtime checks a module's `Py_mod_abi` slot.
  **Superseded by ADR 0078:** `.abi3-<multiarch>.so` and `.abi3.so` follow the own suffix;
  `.abi3t*.so` is refused like the `.cpython-315*` files below, with the message ADR 0078 gives.
  **Superseded by ADR 0123:** `.abi3t-<multiarch>.so` and `.abi3t.so` follow the `abi3` suffixes
  (CPython's default-build order) and load.
- `.cpython-315-<multiarch>.so` / `.cpython-315t-<multiarch>.so` files are matched after the
  source loaders (a pure-Python module of the same name wins) and refused before `dlopen` with
  `ImportError("<path>: cannot load extension module <name> built for the unsupported ABI
  'cpython-315-darwin': x2 loads only extension modules built against its own headers
  (x2-315-darwin, importlib.machinery.EXTENSION_SUFFIXES); build the package from source with
  x2", name=, path=)`. CPython has no such error.
- `dlopen` uses `sys.getdlopenflags()` (CPython's default `RTLD_NOW`) plus `RTLD_LOCAL` unless
  `RTLD_GLOBAL` is requested (macOS defaults to global otherwise); handles are never closed.
- Hook lookup, init-result errors, the single-phase `m_size == -1` dict-copy cache and
  `exec_dynamic` follow CPython 3.15 (`crates/capi/src/dynload.rs`).
- `_sysconfigdata__darwin_darwin` / `_sysconfigdata__linux_<multiarch>` is a native module
  (`crates/capi/src/sysconfig.rs`): `INCLUDEPY` = this checkout's `capi/include`, `LDSHARED`
  = `cc -bundle -undefined dynamic_lookup` / `cc -shared`, no `libpython`,
  `Py_ENABLE_SHARED = 0`, `WITH_PYMALLOC = 0`.

## Consequences

Wheels built for CPython never load; packages are built from source (`tools/build_numpy.sh`).
The wheel tag derived from `SOABI` is `x2315-x2_315_<multiarch>`.

## Evidence

CPython 3.15.2 on macOS: `EXTENSION_SUFFIXES == ['.cpython-315-darwin.so', '.abi3-darwin.so',
'.abi3.so', '.abi3t-darwin.so', '.abi3t.so', '.so']`, `sys.getdlopenflags() == 2`, missing hook:
`dynamic module does not define module export function (PyModExport_x or PyInit_x)`, bad spec:
`module name must be a string` / `module filename must be a string`, dlopen failure: `dlerror()`
text with `name`/`path` set; punycode hook names match `str.encode("punycode")`.
