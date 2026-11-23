# 0176 — A relocatable installation: `cargo x dist` and one standard-library rule

## Context

`x2` ran only beside its checkout and the oracle install: the standard library was the
build-time pin (`X2_BUILD_STDLIB`, the oracle's `lib/python3.15`, ADR 0014), `INCLUDEPY` the
checkout's `capi/include` (ADR 0078), and x2's C modules (ADR 0082) were found beside the
binary or in the build tree. `sys.prefix`, `sys.base_prefix`, `sys._stdlib_dir` and
`sys.platlibdir` derive from the standard library (ADR 0029), so every installer path named the
oracle's prefix. The frozen importlib bootstrap (ADR 0028) was used only for the pinned path.
`_sysconfigdata` also pointed `WHEEL_PKG_DIR` at `target/wheels`, where
`tools/build_pip_wheel.py` put a patched pip (ADR 0078 decision 7); ADR 0175 replaced that wheel
with an import-time adjustment of `packaging.tags`, and `ensurepip` installs its bundled stock pip.

## Decision

1. **Layout.** `cargo x dist [--out DIR] [--wheel-index URL]` builds the release binary and assembles
   `<out>/x2-<version>-<os>-<arch>/` (default `<out>` `target/dist`) plus a `.tar.gz` of it:

   | Path | Content |
   |---|---|
   | `bin/x2` | the binary; `python`, `python3`, `python3.15` are relative links to it |
   | `lib/python3.15/` | the standard library the binary runs against (its pin), without `__pycache__`/`.pyc`, `site-packages` contents (its `README.txt` stays), CPython's `lib-dynload/*.cpython-*` modules (an empty `lib-dynload` is dropped), `config-3.15-*`, `_sysconfigdata_*`, `_sysconfig_vars_*`, `build-details.json` and the installer's `EXTERNALLY-MANAGED`; `ensurepip/_bundled` stays |
   | `lib/x2/lib-dynload/` | x2's C modules (the directory the binary itself reports) |
   | `lib/x2/bootstrap-digest` | the landmark (decision 3) |
   | `include/python3.15/` | `capi/include` |
   | `LICENSE.txt` | x2's licence (the workspace's SPDX expression) and what CPython's PSF licence (`lib/python3.15/LICENSE.txt`) covers |
   | `pip.conf` | with `--wheel-index`: pip's site configuration naming x2's wheel index (ADR 0177) |

   CPython's `lib/python3.15` naming keeps sysconfig's `posix_prefix` scheme, venv
   `site-packages` paths and `sys.platlibdir` as they are. The headers sit where CPython's
   `INCLUDEPY` does.
2. **One rule for the standard library** (`vm::import::default_stdlib_path`, the single source
   of the directory and everything derived from it): `X2_STDLIB` if set; else the
   `lib/python3.15` of the installation the binary belongs to; else the build-time pin. An
   installation is a directory `<prefix>` holding `lib/x2/bootstrap-digest`, found as the
   parent of the first of the *executable bases* that has one: the running binary's directory
   with symlinks resolved, then, when that directory or its parent holds a `pyvenv.cfg` (a
   `venv --copies` environment), its `home` (`vm::program::install`). The bases also locate
   x2's C modules (`vm::program::dynload_directory`: `<base>/lib-dynload`, then
   `<base>/../lib/x2/lib-dynload`, else the build tree's). Both are computed once per
   process; a build-tree binary pays one failed open for the landmark beside the probes it
   already made. The landmark rather than CPython's `os.py` landmark: a binary copied next to
   another Python's `lib/python3.15` must not adopt it.
3. **Frozen bootstrap.** `vm`'s build script records `X2_BOOTSTRAP_DIGEST`, FNV-1a over the
   names and bytes of the pinned `importlib/_bootstrap.py` and `_bootstrap_external.py`
   (`crates/vm/bootstrap_digest.rs`); `cargo x dist` writes the digest of its copy's files,
   computed by the same file, into the landmark. The compiled-in bootstrap runs for the pin, and
   for an installation whose landmark records the binary's digest; an `X2_STDLIB` override
   other than the pin, a mismatched landmark (a binary of another build dropped into the
   installation) or audit callbacks compile the sources as before.
4. **`_sysconfigdata`.** In an installation `INCLUDEPY`/`CONFINCLUDEPY` are
   `<prefix>/include/python3.15`, `BINDIR` `<prefix>/bin`, `LIBDIR`/`LIBPL` `<prefix>/lib`;
   a build-tree binary keeps the checkout's `capi/include` and its own directory.
   `WHEEL_PKG_DIR` is gone (amends ADR 0078 decision 7): `ensurepip` installs its bundled pip.
5. x2's owned library (ADR 0165) and the `get_paths()['include']` override (`{INCLUDEPY}`) key
   off `default_stdlib_path()` and `INCLUDEPY`, so they follow the installation unchanged.

## Evidence

- `cargo x dist` on macOS arm64 (Nov 23): a 37 MB directory, a 13 MB `.tar.gz`, landmark
  `b992cc3f21220258`. The tarball was extracted to a fresh temporary directory and run under
  `env -i HOME=$HOME PATH=/usr/bin:/bin`:
  - `sys.prefix`, `sys.base_prefix`, `sys._stdlib_dir`, every `sys.path` entry, `INCLUDEPY` and
    `sysconfig.get_paths()` all named the copy. `WHEEL_PKG_DIR` was `None`.
  - `ssl`, `sqlite3`, `decimal`, `readline` and `json` imported.
  - `x2 -m venv` installed the bundled stock pip. `pip install six` worked.
  - `pip install --no-binary :all: markupsafe` compiled with `-I<copy>/include/python3.15`, and
    `markupsafe.escape('<')` gave `&lt;`.
  - A `--copies` venv found the copy's standard library and `lib-dynload`.
  - `bcrypt`, `psutil` and `cryptography` installed from their `abi3` wheels through ADR 0175's
    tags.
  - Startup (`-c pass`, hyperfine, 30 runs) took 12.8 ± 2.3 ms in the installation and
    12.9 ± 1.4 ms for the build-tree binary.
- macOS `tar` stores extended attributes as `._*` entries. The archive is written with
  `COPYFILE_DISABLE=1`; without it, the extracted `._activate` files made `venv` warn.
- Unit tests: `vm::import::stdlib_path_tests` (override, installation and pin cases and the
  bootstrap decision), `vm::program::tests::an_installation_is_found_by_its_landmark_above_a_base`,
  xtask's `dist::tests` (which standard-library entries are copied).
- The installation's C modules link the system libraries the build found (Homebrew OpenSSL,
  Tcl/Tk): the directory moves within a machine, not to one without those libraries.
