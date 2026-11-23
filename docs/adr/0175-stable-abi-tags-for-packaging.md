# 0175 — x2 adjusts every `packaging.tags` module it imports to offer CPython's stable-ABI tags

## Context

x2 loads binaries built for CPython's stable ABI (`.abi3.so`, ADR 0078; `.abi3t.so`, ADR
0123), but installers do not offer it such wheels: `packaging.tags` gives `abi3` tags only to
interpreters named `cp`, and pip's `get_supported()` calls its vendored `generic_tags()` for
x2, which yields `x2315-x2_315_<multiarch>-<plat>` and `x2315-none-<plat>` only. ADR 0078
decision 7 answered with a patched pip wheel (`tools/build_pip_wheel.py` → `target/wheels`,
found through `WHEEL_PKG_DIR`), which only `x2 -m venv`/`ensurepip` installed: `pip install
-U pip` replaced it with stock pip and dropped the tags, standalone `packaging` and the copies
other tools vendor (setuptools) never had them, and each bundled pip version needed a review.

PyPy has the same problem and solves it without a pip fork: a startup hook adjusts every
`packaging.tags` module as it is imported (pypy/pypy PR #5578).

## Decision

1. **Tags.** For the running x2 only, `generic_tags` yields `cp315-abi3-<plat>` down to
   `cp32-abi3-<plat>` (each version for every platform, the order `cpython_tags` gives them on
   CPython's GIL build) between x2's own ABI tags and the `x2315-none-<plat>` tags. The guard
   is `sys.implementation.name == "x2"` and an `interpreter` argument (computed as
   `interpreter_name() + interpreter_version()` when omitted) equal to
   `"x2" + interpreter_version()`; pip's explicit `--implementation`/`--python-version` runs
   name another interpreter and get the original tags. `cp315-abi3` is offered (ADR 0078's
   patch stopped at `cp314`) because x2 loads the `.abi3t.so` files that `cp315-abi3.abi3t`
   wheels hold. No `abi3t` tag: CPython's GIL build offers none (packaging's
   `_abi3t_applies` is false when not threaded), and dual-tagged wheels match through `abi3`.
   Stock `cp315-cp315` wheels stay refused (ADR 0172).
2. **Mechanism.** When x2's importer has executed a module named `packaging.tags` or
   `<package>.packaging.tags` (`pip._vendor.packaging.tags`,
   `setuptools._vendor.packaging.tags`, …), and before the import returns, it passes the module
   to `_x2_tags.adjust` (`lib/_x2_tags.py`, an x2-owned library module, ADR 0165; the
   standard library has no module of that name, and the overlay serves it from the standard
   library's root). The check sits in `vm::import`'s `load_locked`, after the spec's loader
   ran, so it covers every loader (source, code cache, `.pyc`, zip) and `from
   pip._vendor.packaging.tags import generic_tags` binds the adjusted function. It is a
   string-suffix test on a name the importer already holds; no Python-level `meta_path`
   finder is installed.
3. **Adjuster.** `adjust` replaces `generic_tags` with a wrapper that computes `platforms`
   once, passes the same list to the original and inserts the `cp3X-abi3` tags before the
   first `none`-ABI tag. A module without `Tag`, `generic_tags`, `interpreter_name`,
   `interpreter_version` and `platform_tags`, or whose `generic_tags` lacks the
   `(interpreter, abis, platforms, *, warn)` signature (another `packaging` version), is left
   unchanged. Without x2's own library (`X2_OWN_LIB=0`, no writable user cache) the module is
   not adjusted.
4. **Cutover.** `tools/build_pip_wheel.py` is deleted; `x2 -m venv` installs the oracle's
   bundled pip unchanged, and `capi/tests/abi3wheels/run.sh` uses it.

## Consequences

The tags survive `pip install -U pip` and apply to standalone `packaging` (`sys_tags()`) and to
any vendored copy, with nothing to review per pip release while `generic_tags` keeps its
signature. uv is unaffected: it computes tags in Rust and rejects implementations it does not
know. The upstream route stays open, as for PyPy: a `packaging` change letting a non-CPython
interpreter declare that it loads CPython's stable ABI would make the adjuster unnecessary. One
proposal: offer `cp3X-abi3` to a non-`cp` interpreter whose `importlib.machinery.EXTENSION_SUFFIXES`
holds an `.abi3` suffix. pip's `pep425tags` did that before pypa/pip#7367, and packaging #238
asked for it. uv needs its own change as well; it rejects unknown implementations
(`Unknown implementation: x2`).

ADR 0177 adds a second adjusted module (`venv`, `_x2_venv`). The importer maps the module name
to its owned adjuster (`vm::import::adjuster`).

## Evidence

On the oracle (CPython 3.15.2, macOS arm64) with `sys.implementation.name` set to `x2`,
`_x2_tags.adjust` applied to pip 26.2.2's vendored `packaging` (26.2), standalone `packaging`
26.3 and pip 26.3's vendored copy made `sys_tags()` yield 1568 tags: the own-ABI tags, then
`cp315-abi3-macosx_27_0_arm64` … `cp32-abi3-macosx_10_4_universal2`, then
`x2315-none-macosx_27_0_arm64`, no `abi3t`; `generic_tags("pp311", …)` matched the original,
and `generic_tags("x2315", ["x2_315_x"], iter(["p1", "p2"]))` yielded the 2 own, 28 `abi3` and
2 `none` tags in that order.

On x2 (macOS arm64, Nov 23):
- A fresh `x2 -m venv` got stock pip 26.2.2. `pip debug --verbose` listed
  `x2315-x2_315_darwin-…`, then `cp315-abi3` … `cp32-abi3`, then `x2315-none-…`.
- `pip install bcrypt cryptography` took `bcrypt-5.0.0-cp39-abi3-macosx_10_12_universal2` and
  `cryptography-50.0.2-cp315-abi3.abi3t-macosx_11_0_arm64`; its `_rust.abi3t.so` loaded and a
  Fernet round trip worked.
- After `pip install -U pip` (26.3 from PyPI), `psutil` still came from
  `psutil-7.2.2-cp36-abi3-macosx_11_0_arm64`.
- Standalone `packaging` 26.3's `sys_tags()` held `cp314-abi3` and `cp315-abi3`.
- `capi/tests/abi3wheels/run.sh` with stock pip: 13 of 13 wheels gave the oracle's output.
