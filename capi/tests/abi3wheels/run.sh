#!/bin/sh
# The stable-ABI wheel smoke suite (PLAN-2 Phase 15, ADR 0078): 13 pinned `abi3` wheels from
# PyPI, installed with x2's own pip into an x2 venv and with the oracle's pip into a host venv;
# each smoke_<pkg>.py runs under both and the outputs (with the exit status) must be identical.
#
#   capi/tests/abi3wheels/run.sh [X2 [WORKDIR]]     (network access required)
#
# x2's pip offers `cp3X-abi3` tags only when ensurepip installs the patched wheel that
# tools/build_pip_wheel.py writes into target/wheels (x2's sysconfig WHEEL_PKG_DIR); this
# script builds it first. pip's progress bars start a thread, so they are off (PIP_PROGRESS_BAR).
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../.." && pwd)
X2_ARG=${1:-$ROOT/target/release/x2}
X2=$(cd "$(dirname "$X2_ARG")" && pwd)/$(basename "$X2_ARG")
WORK=${2:-$ROOT/target/abi3wheels}
HOSTPY=${HOSTPY:-$(uv python find "$(cat "$ROOT/corpus/ORACLE")")}
PKGS="bcrypt==5.0.0 cramjam==2.1.0 nh3==0.3.7 psutil==7.2.2 rpds-py==0.7.1 safetensors==0.8.0
      charset-normalizer==3.5.2 uuid-utils==1.2.0 css-inline==0.23.1 jsonschema-rs==0.60.3
      html-to-markdown==3.19.0 hf-xet==1.8.0 watchfiles==1.3.0"
export PIP_PROGRESS_BAR=off PIP_DISABLE_PIP_VERSION_CHECK=1

"$HOSTPY" "$ROOT/tools/build_pip_wheel.py" > /dev/null || exit 2
mkdir -p "$WORK"
[ -x "$WORK/lvenv/bin/python" ] || "$X2" -m venv "$WORK/lvenv" || exit 2
[ -x "$WORK/hvenv/bin/python" ] || "$HOSTPY" -m venv "$WORK/hvenv" || exit 2
"$WORK/lvenv/bin/python" -m pip install -q --only-binary=:all: $PKGS || exit 2
"$WORK/hvenv/bin/python" -m pip install -q --only-binary=:all: $PKGS || exit 2

fail=0
for t in "$HERE"/smoke_*.py; do
    name=$(basename "$t" .py)
    "$WORK/hvenv/bin/python" "$t" > "$WORK/$name.host" 2>&1
    echo "exit $?" >> "$WORK/$name.host"
    "$WORK/lvenv/bin/python" "$t" > "$WORK/$name.x2" 2>&1
    echo "exit $?" >> "$WORK/$name.x2"
    if cmp -s "$WORK/$name.host" "$WORK/$name.x2"; then
        echo "PASS $name"
    else
        echo "FAIL $name   (replay: $WORK/lvenv/bin/python $t)"
        diff "$WORK/$name.host" "$WORK/$name.x2" | head -20
        fail=1
    fi
done
exit $fail
