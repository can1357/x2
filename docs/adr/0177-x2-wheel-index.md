# 0177 — x2's own wheel index for packages that ship only version-specific CPython wheels

## Context

x2 installs pure-Python wheels, `py3-none-<platform>` binaries and CPython's stable-ABI
wheels (ADR 0078, 0123, 0175). It refuses stock `cp315-cp315` wheels (ADR 0172). On PyPI's
download ranking (Nov 1) the latest releases of 48 of the top 500 projects ship only
version-specific compiled wheels, about 12% of their downloads. They include numpy, pandas,
scipy, pillow, pydantic-core, pyyaml, markupsafe, cffi, jiter, rpds-py, orjson, lxml, grpcio
and regex. Dependency closures reach them often: 12 of 22 popular stacks (fastapi[standard],
openai, anthropic, langchain, transformers, jupyterlab, pandas, scikit-learn, matplotlib,
streamlit, flask, mypy) need at least one. On x2 every install of those built them from
source. That needs a C (and often Rust or Fortran) toolchain, takes minutes for numpy or
scipy, and for PyO3 packages produced binaries with CPython's layouts compiled in until PyO3
learns about x2 (`target/scratch/pyo3-x2/`).

Other implementations faced the same gap. GraalPy hosts its own index with a patched pip.
Pyodide built more than 300 packages itself before PEP 783. Projects rarely add a new
implementation's tag to their release builds (PyPy and GraalPy needed years, and coverage is
thin).

## Decision

1. **Builder.** `tools/wheels/build.py` (host Python) builds the projects pinned in
   `tools/wheels/packages.toml` with x2 and publishes those that pass into a static PEP 503
   index, `target/wheelhouse/simple/`. For each project:
   - a clean x2 venv runs `pip wheel --no-deps --no-binary NAME NAME==VERSION`, with build
     isolation and the wheelhouse as an extra index, so build dependencies such as numpy come
     from it;
   - `delocate-wheel` bundles the non-system dylibs;
   - a fresh x2 venv installs the wheel and runs the project's smoke snippet, which must print
     what the oracle prints with the PyPI wheel;
   - the wheel is published, and the index (with `#sha256=` and `data-requires-python`) and
     `report.json` are rewritten.

   PyO3 projects build with the `cfg(X2)` PyO3 from `target/scratch/pyo3-x2/cargo-config.toml`,
   placed as the builds' own `CARGO_HOME` configuration. The builder checks that the wheel
   contains the patched PyO3, and refuses to publish a PyO3 wheel built without it.
2. **Installation configuration.** `cargo x dist --wheel-index URL` (ADR 0176) writes the
   installation's `pip.conf`, pip's site configuration for `sys.prefix`:
   `extra-index-url = URL` and `prefer-binary = true`. A wheel built for x2 is then chosen over
   a newer source distribution, which would otherwise be built on every install. The price is
   that a newer release reaches x2 users only once the index has it, or with
   `--no-prefer-binary`.
3. **Virtual environments inherit it.** pip reads `<sys.prefix>/pip.conf`, which in a venv is
   the environment's own. x2's importer passes `venv` to the owned module `_x2_venv`
   (ADR 0165; the importer's name-to-adjuster table of ADR 0175, `vm::import::adjuster`). Its
   `adjust` wraps `EnvBuilder.create_configuration` so that a new environment gets a copy of
   `<sys.base_prefix>/pip.conf` when it has none. A build-tree binary's base prefix is the
   oracle's, which has no such file, so nothing changes there.
4. **Hosting** is not decided yet (user, Nov 23). The index is static files, so any HTTP
   server, bucket or GitHub Pages serves it. The first batch covers macOS arm64. Its
   delocated wheels carry the platform tag their bundled Homebrew libraries need, which is
   newer than `macosx_11_0` for some projects. Linux needs manylinux containers and
   `auditwheel`.

## Consequences

`pip install` in a venv of an installation made with `--wheel-index` takes x2 wheels for the
indexed projects and PyPI for everything else, with no compiler. An index lags PyPI, so
`prefer-binary` trades freshness for not building. Projects that move to `abi3`/`abi3t` leave
the index, because PyPI's wheels then load directly (ADR 0175). uv cannot install into x2
environments until it knows the implementation; that is an upstream change, drafted but not
filed.

## Evidence

On macOS arm64, Nov 23, an installation from `cargo x dist --wheel-index
file:///work/x2/target/wheelhouse/simple` was extracted to a temporary directory.
`x2 -m venv v` copied `pip.conf`. `v/bin/python -m pip install pyyaml markupsafe pydantic
numpy` then took these wheels from the index, with no source build:
- `pyyaml-6.0.4-x2315-x2_315_darwin-macosx_26_0_arm64`
- `markupsafe-3.0.4-…-macosx_11_0_arm64`
- `numpy-2.5.5-…-macosx_14_0_arm64`
- `pydantic_core-2.50.5-…-macosx_11_0_arm64`

The pure-Python dependencies came from PyPI. A `yaml.CLoader` round trip, `markupsafe.escape`,
numpy arithmetic and a pydantic model gave the expected values. The whole install took 6 s.

First batch (Nov 23): 44 of 46 projects are published, each with a smoke test whose output
matched the oracle's PyPI wheel. The two missing ones are greenlet (ADR 0179, in progress) and
numba (`docs/design/numba.md`). Some projects needed changes:
- **x2 fixes**, listed in `docs/pip-status.md`: pandas, scipy, scikit-learn, matplotlib,
  pyarrow, lxml, asyncpg, zope.interface, contourpy, psycopg2-binary.
- **Source patches** (`patches`, applied with `patch -p1` behind `X2_CAPI`/`cfg(X2)`, so
  CPython builds are unchanged): librt (so `pip install mypy` works), orjson, ormsgpack,
  ddtrace (no profiler).
- **macOS deployment target above 11.0**, because their bundled libraries come from Homebrew
  (each documented in `packages.toml`): scipy, psycopg2-binary, pyarrow, scikit-learn,
  llvmlite.
