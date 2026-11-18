#!/bin/sh
# Build numpy from source against x2's C API headers (capi/include), install it into a
# directory on x2's path and optionally run a numpy test subset under x2
# (docs/design/capi-study.md section 4.2, ADR 0056).
#
#   tools/build_numpy.sh [X2 [WORKDIR]]          (network access required)
#   NUMPY_TESTS=1 tools/build_numpy.sh ...        also run the Gate 12 test subsets
#   JOBS=4 tools/build_numpy.sh ...               limit the ninja jobs
#   NUMPY_SKIP_BUILD=1 tools/build_numpy.sh ...   reuse the build installed in WORKDIR/site: only
#                                                 the smoke comparison (and NUMPY_TESTS)
#   HOSTPY=python3.15                             the host CPython (default: the oracle)
#
# Who runs what:
#  - everything that only downloads, configures, generates or compiles may use the host:
#    pip (into WORKDIR/hvenv: Cython, ninja, meson-python, pyproject-metadata, packaging,
#    installer, pytest, hypothesis), numpy's vendored meson (WORKDIR/bin/meson runs it under
#    HOSTPY), Cython (Cython's generated C selects its limited-API paths through capi/include's
#    pyconfig.h), ninja and the C/C++ compilers;
#  - everything that asks "what is the target interpreter" runs under x2: meson-python's
#    build_wheel (the wheel tag x2315-x2_315_<multiarch> from x2's sysconfig), meson's
#    python introspection (meson-python's native file names x2: INCLUDEPY = capi/include,
#    EXT_SUFFIX = .x2-315-<multiarch>.so, LIBPYTHON '' so extensions link with
#    -undefined dynamic_lookup / -shared against the symbols x2 exports), numpy's code
#    generators that meson runs with `py.full_path()`, the installer and the tests.
# No pip, venv, ssl or threads are needed under x2: the pure-Python build tools are put on
# x2's path with PYTHONPATH (WORKDIR/hvenv's site-packages), and the wheel is unpacked by
# `installer` into WORKDIR/site. numpy itself is not patched.
# The build runs x2 with its defaults (the JIT and the baseline tier on); the smoke test and
# the test subsets name their tiers: the defaults, and the interpreter alone (`--jit=off
# --baseline=off`); the subsets also run the tracing JIT alone (`--jit=on --baseline=off`).
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
X2_ARG=${1:-$ROOT/target/release/x2}
X2=$(cd "$(dirname "$X2_ARG")" && pwd)/$(basename "$X2_ARG")
WORK=${2:-$ROOT/target/numpy}
HOSTPY=${HOSTPY:-$(uv python find "$(cat "$ROOT/corpus/ORACLE")")}
NUMPY_VERSION=${NUMPY_VERSION:-2.5.5}
CYTHON_VERSION=${CYTHON_VERSION:-3.3.1}
MESONPY_VERSION=${MESONPY_VERSION:-0.22.1}
PYTEST_VERSION=${PYTEST_VERSION:-9.2.0}
# the last hypothesis release without a compiled part (later releases ship an abi3t extension, which
# x2 does not load: ADR 0056)
HYPOTHESIS_VERSION=${HYPOTHESIS_VERSION:-6.155.7}

[ -x "$X2" ] || { echo "build_numpy: $X2 is not executable (cargo build --release)" >&2; exit 1; }
mkdir -p "$WORK/bin" "$WORK/site" "$WORK/dist"
WORK=$(cd "$WORK" && pwd)
SRC=$WORK/numpy-$NUMPY_VERSION

if [ "${NUMPY_SKIP_BUILD:-0}" = 1 ]; then
    [ -f "$WORK/site/numpy/__init__.py" ] && [ -x "$WORK/hvenv/bin/python" ] || {
        echo "build_numpy: NUMPY_SKIP_BUILD=1 but $WORK holds no build" >&2; exit 1; }
else
    # 1. host: build tools in a host venv; Cython and ninja on PATH
    [ -x "$WORK/hvenv/bin/python" ] || "$HOSTPY" -m venv "$WORK/hvenv"
    "$WORK/hvenv/bin/python" -m pip install -q "cython==$CYTHON_VERSION" ninja \
        "meson-python==$MESONPY_VERSION" pyproject-metadata packaging installer
    ln -sf "$WORK/hvenv/bin/cython" "$WORK/bin/cython"
    ln -sf "$WORK/hvenv/bin/ninja" "$WORK/bin/ninja"
    HSITE=$("$WORK/hvenv/bin/python" -c 'import sysconfig; print(sysconfig.get_path("purelib"))')

    # the numpy sdist
    if [ ! -d "$SRC" ]; then
        "$HOSTPY" - "$NUMPY_VERSION" "$WORK" <<'EOF'
import json, sys, tarfile, urllib.request
version, work = sys.argv[1], sys.argv[2]
with urllib.request.urlopen("https://pypi.org/pypi/numpy/%s/json" % version) as r:
    url = next(u["url"] for u in json.load(r)["urls"] if u["packagetype"] == "sdist")
path = "%s/numpy-%s.tar.gz" % (work, version)
urllib.request.urlretrieve(url, path)
with tarfile.open(path) as t:
    t.extractall(work, filter="data")
EOF
    fi

    # 2. host: numpy's vendored meson under the host interpreter (meson-python runs $MESON)
    cat > "$WORK/bin/meson" <<EOF
#!/bin/sh
exec "$HOSTPY" "$SRC/vendored-meson/meson/meson.py" "\$@"
EOF
    chmod +x "$WORK/bin/meson"

    case "$(uname)" in
        # ILP64 Accelerate (macOS 13.3+), so the build matches the PyPI wheel's 64-bit
        # BLAS/LAPACK (linalg's test_blas64_* tests run instead of xfailing)
        Darwin) SETUP_ARGS='"-Dblas=accelerate", "-Dlapack=accelerate", "-Duse-ilp64=true"' ;;
        *) SETUP_ARGS='"-Dallow-noblas=true"' ;;
    esac
    COMPILE_ARGS=${JOBS:+"\"-j$JOBS\""}

    # 3. x2: build the wheel (x2315-x2_315_<multiarch>) with meson-python, without pip
    rm -f "$WORK"/dist/numpy-*.whl
    (cd "$SRC" && PATH=$WORK/bin:$PATH MESON=$WORK/bin/meson PYTHONPATH=$HSITE \
        "$X2" -c "
import mesonpy
print(mesonpy.build_wheel('$WORK/dist', {'build-dir': '$WORK/build',
                                          'setup-args': [$SETUP_ARGS],
                                          'compile-args': [${COMPILE_ARGS:-}]}))
")

    # 4. x2: unpack the wheel into WORKDIR/site (installer does not check wheel tags)
    rm -rf "$WORK/site/numpy" "$WORK"/site/numpy-*.dist-info
    PYTHONPATH=$HSITE "$X2" -m installer --destdir "$WORK/site-root" --prefix / "$WORK"/dist/numpy-*.whl
    X2_PURELIB=$(PYTHONPATH=$HSITE "$X2" -c 'import sysconfig; print(sysconfig.get_path("purelib", vars={"base": "/", "platbase": "/"}))')
    cp -R "$WORK/site-root$X2_PURELIB/." "$WORK/site/"
    rm -rf "$WORK/site-root"
fi
HSITE=$("$WORK/hvenv/bin/python" -c 'import sysconfig; print(sysconfig.get_path("purelib"))')

# 5. smoke test from outside the source tree (so the installed numpy is imported): the same
#    script under x2 (its defaults, then the interpreter alone) and under the host Python with
#    the PyPI numpy wheel; outputs must match
cd "$WORK"
"$WORK/hvenv/bin/python" -m pip install -q "numpy==$NUMPY_VERSION"
"$WORK/hvenv/bin/python" "$ROOT/capi/tests/numpy/smoke.py" > "$WORK/smoke.cpython.txt" 2>&1
PYTHONPATH=$WORK/site "$X2" "$ROOT/capi/tests/numpy/smoke.py" > "$WORK/smoke.x2.txt" 2>&1 || true
PYTHONPATH=$WORK/site "$X2" --jit=off --baseline=off "$ROOT/capi/tests/numpy/smoke.py" \
    > "$WORK/smoke.x2-interp.txt" 2>&1 || true
for mode in x2 x2-interp; do
    if diff -u "$WORK/smoke.cpython.txt" "$WORK/smoke.$mode.txt" > "$WORK/smoke.$mode.diff"; then
        echo "smoke ($mode): identical to CPython ($(wc -l < "$WORK/smoke.$mode.txt") lines)"
    else
        echo "smoke ($mode): differs from CPython, see $WORK/smoke.$mode.diff"
        head -40 "$WORK/smoke.$mode.diff"
        SMOKE_FAILED=1
    fi
done
echo "numpy installed in $WORK/site (PYTHONPATH=$WORK/site $X2 ...)"

[ "${NUMPY_TESTS:-0}" = 1 ] || exit "${SMOKE_FAILED:-0}"

# Gate 12 test subsets: numpy's test modules listed in capi/tests/numpy/gate12.txt, one process
# per module, under the host Python with the PyPI wheel and under x2 (pytest and hypothesis from
# WORKDIR/pytest-site, pure Python) three times: the interpreter alone (--jit=off --baseline=off),
# the tracing JIT alone (--jit=on --baseline=off) and x2's defaults; minus the tests in
# capi/tests/numpy/deselect.txt (with their reasons). Every listed module must pass on x2, in every
# mode, as many tests as on CPython, with no failures or errors; the totals are printed last.
"$WORK/hvenv/bin/python" -m pip install -q "pytest==$PYTEST_VERSION" "hypothesis==$HYPOTHESIS_VERSION"
"$WORK/hvenv/bin/python" -m pip install -q --upgrade --target "$WORK/pytest-site" \
    "pytest==$PYTEST_VERSION" "hypothesis==$HYPOTHESIS_VERSION"
MODULES=$(grep -v '^#' "$ROOT/capi/tests/numpy/gate12.txt" | grep -v '^$')
DESELECT=$ROOT/capi/tests/numpy/deselect.txt
TOOL=$ROOT/capi/tools/numpy_tests.py
CPYTHON_NUMPY=$("$WORK/hvenv/bin/python" -c 'import numpy, os; print(os.path.dirname(numpy.__file__))')
# shellcheck disable=SC2086
"$WORK/hvenv/bin/python" "$TOOL" run "$WORK/hvenv/bin/python" "$CPYTHON_NUMPY" \
    "$WORK/tests.cpython.json" --deselect "$DESELECT" $MODULES
# shellcheck disable=SC2086
PYTHONPATH=$WORK/site:$WORK/pytest-site "$WORK/hvenv/bin/python" "$TOOL" run "$X2" \
    "$WORK/site/numpy" "$WORK/tests.x2-interp.json" --flag=--jit=off --flag=--baseline=off \
    --timeout 300 --deselect "$DESELECT" $MODULES
# shellcheck disable=SC2086
PYTHONPATH=$WORK/site:$WORK/pytest-site "$WORK/hvenv/bin/python" "$TOOL" run "$X2" \
    "$WORK/site/numpy" "$WORK/tests.x2-jit.json" --flag=--jit=on --flag=--baseline=off \
    --timeout 600 --deselect "$DESELECT" $MODULES
# shellcheck disable=SC2086
PYTHONPATH=$WORK/site:$WORK/pytest-site "$WORK/hvenv/bin/python" "$TOOL" run "$X2" \
    "$WORK/site/numpy" "$WORK/tests.x2-default.json" --timeout 600 --deselect "$DESELECT" $MODULES
status=${SMOKE_FAILED:-0}
for mode in interp jit default; do
    "$WORK/hvenv/bin/python" "$TOOL" compare --require-all "$WORK/tests.cpython.json" \
        "$WORK/tests.x2-$mode.json" > "$WORK/tests.compare-$mode.txt" || status=1
    grep -v ' yes ' "$WORK/tests.compare-$mode.txt" | grep -v '^$' | sed "s/^/$mode: /"
done
exit $status
