#!/bin/sh
# Symbol-export spike (capi/README.md "Symbol export"): does a fat-LTO Rust executable export
# #[no_mangle] symbols of an rlib dependency so that a dlopen()ed extension resolves them?
#
# Variants (each in its own target dir under target/export-spike/):
#   plain        no flag, no link args                       expected: symbols missing
#   dynamic      -Wl,-export_dynamic / --export-dynamic only expected: missing (LTO internalizes)
#   z            RUSTFLAGS=-Zexport-executable-symbols       expected: exported
#   z-list       -Z + -exported_symbols_list / --dynamic-list (x2's plan)
#   z-dynamic    -Z + -export_dynamic / --export-dynamic
#   cdylib       rt built as a cdylib (the fallback: runtime in libx2, thin launcher)
#
# Usage: sh capi/tests/export_spike/run.sh   (from anywhere; needs cargo and cc)
set -u
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
out="$root/target/export-spike"
mkdir -p "$out"
case "$(uname)" in
    Darwin) ldflags="-bundle -undefined dynamic_lookup"; libext=dylib ;;
    *) ldflags="-shared -fPIC"; libext=so ;;
esac
cc $ldflags -o "$out/ext.so" "$here/ext.c" || exit 1
symbols="Py_SpikeAdd PyUnicode_SpikeLength PyArg_SpikeSum _Py_SpikeDealloc _PyX2_SpikeHelper PyLong_SpikeDouble PyErr_SpikeUnused PyFloat_SpikeHalf PySpike_Data PySpike_Const"

count_exports() {
    found=0
    for name in $symbols; do
        if nm -g "$1" 2>/dev/null | grep -Eq " [TDSRB] _?$name\$"; then
            found=$((found + 1))
        fi
    done
    echo "$found"
}

variant() {
    name=$1 flags=$2 export=$3
    dir="$out/$name"
    if ! (cd "$here" && CARGO_TARGET_DIR="$dir" RUSTFLAGS="$flags" SPIKE_EXPORT="$export" \
          cargo build --release -q -p app 2>"$dir.log"); then
        echo "$name: build failed (see $dir.log)"
        return
    fi
    bin="$dir/release/spike"
    exported=$(count_exports "$bin")
    if result=$("$bin" "$out/ext.so" 2>&1); then status=ok; else status=FAIL; fi
    echo "$name: $exported/10 symbols exported; run: $status: $result"
}

mkdir -p "$out/plain" "$out/dynamic" "$out/z" "$out/z-list" "$out/z-dynamic" "$out/cdylib"
variant plain "" none
variant dynamic "" dynamic
variant z "-Zexport-executable-symbols" none
variant z-list "-Zexport-executable-symbols" list
variant z-dynamic "-Zexport-executable-symbols" dynamic

# Fallback: the runtime as a cdylib exports #[no_mangle] items by design.
if (cd "$here" && CARGO_TARGET_DIR="$out/cdylib" cargo rustc --release -q -p rt --crate-type cdylib \
      2>"$out/cdylib.log"); then
    lib="$out/cdylib/release/librt.$libext"
    echo "cdylib: $(count_exports "$lib")/10 symbols exported by $(basename "$lib")"
else
    echo "cdylib: build failed (see $out/cdylib.log)"
fi
echo "exported Py* symbols of the z-list binary:"
nm -gU "$out/z-list/release/spike" 2>/dev/null | grep -i " _*py" || nm -g --defined-only "$out/z-list/release/spike" | grep -i " py"
