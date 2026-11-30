# 0082 — CPython's C stdlib modules ship as extension files built from vendored sources

## Context

Several stdlib modules exist only in C in CPython and x2 had none of them: `_ssl` (so no
`https`, no `urllib` over https, no `pip`), `readline`, `_curses`, the `_decimal`/`_asyncio`
accelerators and others (`TODO.md` §5). PLAN-2 Phase 15 names the route: CPython's own
`Modules/*.c` compiled against x2's C API instead of a Rust port per module (the route ADRs
0048, 0049 and 0077 took). Three questions needed an answer:

1. **Packaging.** The oracle links `_ssl` and `_hashlib` statically (`sys.builtin_module_names`).
   x2 could do the same (compile the C into a static library from a build script, link it into
   `x2`, and add a built-in init table to the C API), or build loadable extension files.
2. **CPython internals.** The sources include `pycore_*.h` headers (not shipped in
   `capi/include`, ADR 0055) and reach into private structures (`PyOSErrorObject` fields, the
   `PySocketSockObject` layout behind `_socket.CAPI`).
3. **Absent libraries.** OpenSSL, readline and ncurses are external; a build machine or a target
   may lack them.

## Decision

- **Sources.** CPython 3.15.2's files are vendored under `capi/modules/` in CPython's
  `Modules/` layout (`_ssl.c`, `_ssl/*.c`, `_ssl_data_*.h`, `clinic/*.c.h`, `socketmodule.h`,
  ...). Every x2 change is marked `x2:` in the source and recorded as a unified diff against
  the pristine files in `capi/modules/PATCHES`. Patched `.c` files carry `#line` directives
  after each changed region, so `__LINE__` (which OpenSSL error messages print as
  `(_ssl.c:NNNN)`) stays CPython's.
- **Internal headers.** `capi/modules/shim/pycore_*.h` replace the internal headers a module
  includes with the minimum it uses: declarations of private functions x2 exports
  (`_PyArg_UnpackKeywords`, `_PyArg_BadArgument`, ...) with CPython's fast-path macros, and
  `static inline` copies of small CPython helpers (`_PyLong_*_Converter`, `_PyDeadline_*`,
  `_PyTime_AsMilliseconds`, `_PyTuple_FromPair`). Nothing in `shim/` is part of the C API.
- **Private structures.** Code that reads a private layout is patched to use public API:
  `SSLError.__str__` reads `strerror` and `args` as attributes. `_socket` is native x2 code and
  exports no `CAPI` capsule; the vendored `socketmodule.h` builds the API object from
  `_socket.socket`, `_socket.error` and `_socket.timeout`, and `PySocketSockObject` becomes a
  snapshot (`sock`, `sock_fd`, `sock_timeout`) that `_ssl.c` fills at the start of each
  operation through the base type's `fileno()` and `gettimeout()` (so subclass overrides are
  not consulted, as CPython reads the fields).
- **SSL errors.** `_ssl` builds its private OpenSSL reason and library dictionaries on the
  first error with an OpenSSL code, not at import. The dictionaries are published together
  per module so errors reuse the same strings and the vendored tables keep their lookup
  precedence.
- **Packaging.** Each module becomes an extension file `<name>.x2-315-<multiarch>.so` (ADR
  0056), not part of the executable. `crates/vm/build.rs` runs `crates/vm/build_cext.rs`, which
  compiles the table `MODULES` with the system C compiler (`$CC`, else `cc`) against
  `capi/include` (`-bundle -undefined dynamic_lookup` on macOS, `-shared` on Linux, `-arch` for
  the Cargo target on macOS) into `$OUT_DIR/lib-dynload/` and copies them to
  `<profile dir>/lib-dynload` (`target/release/lib-dynload`, beside `target/release/x2`).
  `sys.path` lists x2's module directory before the stdlib's `lib-dynload` (ADR 0124; after it
  until then)
  (`vm::program::dynload_directory`): the first of `<binary dir>/lib-dynload` and
  `<binary dir>/../lib/x2/lib-dynload` that exists, for the binary's resolved path and then
  a `venv --copies` environment's `home`, else the building profile's `lib-dynload`, else the
  newest `lib-dynload` in `vm`'s `$OUT_DIR` under that profile (a build cache replaying the
  script restores only `$OUT_DIR`). `x2` compiles in the profile from its own `OUT_DIR`
  (`vm::program::BuildTree`: only the executable's crate holds a build path, so a target
  directory copied to another checkout names the new tree after its first rebuild). A copied
  installation therefore keeps its modules: copy the binary and its `lib-dynload` directory
  together. Cross builds for another OS build no modules.
- **Dependencies.** Each external library is found by compiling and linking a probe program
  for the target. OpenSSL: `X2_OPENSSL_DIR`, `OPENSSL_DIR`, Homebrew's `openssl@3`
  (`/opt/homebrew`, `/usr/local`), then the compiler's default paths; version 1.1.1 or later
  (CPython's minimum). A module whose library is absent, or whose compilation or link fails, is
  skipped with a cargo warning and its stale file removed: the workspace always builds, and the
  import raises `ModuleNotFoundError` (`Standard library module '_ssl' was not found`, as on a
  CPython configured without OpenSSL; `import ssl` lets it propagate).
- **`_hashlib` stays native Rust** (ADR 0046). It offers the oracle's exact
  `algorithms_available` without OpenSSL and is already a built-in; `_hashopenssl.c` is not
  vendored.

## Consequences

- `import ssl`, `urllib.request.urlopen("https://...")`, `http.client.HTTPSConnection`,
  non-blocking TLS sockets and `asyncio` TLS (`ssl.MemoryBIO`) work and print what the oracle
  prints when both use the same OpenSSL version. x2 uses the system's or Homebrew's OpenSSL, the
  oracle its bundled one, so library-dependent values differ when versions or builds differ:
  `ssl.OPENSSL_VERSION*`, `get_default_verify_paths()` (Homebrew's `openssldir` is
  `/opt/homebrew/etc/openssl@3`, the oracle's `/private/etc/ssl`), and therefore the default
  certificate store of `create_default_context()`.
- A module dynamically linked against OpenSSL does not stop x2 from starting where the library
  is missing at run time: only `import _ssl` fails, with the loader's `ImportError`.
- On macOS the modules export only their `PyInit_*` functions, are dead-stripped and use
  chained fixups; where OpenSSL's static archives exist beside its libraries for the target
  architecture (Homebrew's), `_ssl` links them statically (`build_cext::static_openssl`) and
  loads as one image instead of three: `import _ssl` (with the C API's first initialisation)
  went from 53 M to 30 M instructions. Elsewhere `_ssl` links the libraries.
- The extension directory is inside Cargo's `target/` tree. A copied `x2` binary keeps using
  the directory of the build that produced it; its files are rebuilt by later builds of the same
  profile and target, which add C API symbols but do not remove them.
- An x86-64 build on an arm64 Mac finds no x86-64 OpenSSL in Homebrew's arm64 prefix and ships
  without `_ssl` unless `X2_OPENSSL_DIR` names one.
- `_socket.CAPI` stays absent. A third-party extension that uses it would have to read sockets
  through their methods, as the vendored `_ssl.c` does.
- C API functions the vendored code needed and x2 lacked are added to `crates/capi`
  (`Py_fopen`, `Py_fclose` for `_ssl`).
- `docs/ssl-status.md` has the `test_ssl`/`test_hashlib` comparison.
