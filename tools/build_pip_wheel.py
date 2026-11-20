"""Builds the pip wheel `x2 -m ensurepip` and `x2 -m venv` install (ADR 0078).

CPython's bundled `ensurepip/_bundled/pip-<version>-py3-none-any.whl` is copied with one change:
`pip/_vendor/packaging/tags.py:generic_tags` offers `cp3X-abi3-<platform>` tags (X from 14
down to 2) between x2's own `x2315-x2_315_<multiarch>` ABI and `none`, so pip running on
x2 installs stable-ABI wheels built for CPython, which x2 loads. `abi3t` is not offered
(CPython's default build offers none either), and neither is `cp315-abi3`: from 3.15 on a wheel
tagged `cp315-abi3.abi3t` ships only `.abi3t.so` files (cryptography 50), which x2 loads since
ADR 0123 but no wheel of that kind has been tried yet, so pip keeps picking the same project's
`cp311-abi3` wheel. The wheel's RECORD is rehashed.

x2's `_sysconfigdata` sets `WHEEL_PKG_DIR` to `<checkout>/target/wheels` when that directory
holds a `pip-*.whl`; ensurepip then prefers it over its bundled wheel, else installs stock pip.
The patch below (OLD -> NEW) is reviewed for the oracle's pip 26.2.2 on macOS and 26.3 on
Linux. Both versions select x2 wheel candidates through their vendored `generic_tags`.
Any other bundled pip stops the script until that path and its `packaging` are re-checked.

    python3.15 tools/build_pip_wheel.py [OUTDIR]     (one of the reviewed bundles; default target/wheels)
"""

import base64
import hashlib
import sys
import zipfile
from importlib import resources
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PIP_BUNDLES = {
    f"pip-{version}-py3-none-any.whl": f"pip-{version}.dist-info/RECORD"
    for version in ("26.2.2", "26.3")
}
TAGS = "pip/_vendor/packaging/tags.py"

OLD = """\
    if "none" not in abis:
        abis.append("none")
    for abi in abis:
        for platform_ in platforms:
            yield Tag(interpreter, abi, platform_)
"""
NEW = """\
    if "none" not in abis:
        abis.append("none")
    # x2 loads binaries built for CPython's stable ABI (x2 ADR 0078): offer
    # cp3X-abi3 between x2's own ABI and "none", in cpython_tags' order. From
    # 3.15 on an abi3 wheel may hold only .abi3t binaries (x2 ADR 0123).
    stable = sys.implementation.name == "x2" and interpreter == "x2" + interpreter_version()
    for abi in abis:
        if abi == "none" and stable:
            for minor in range(min(sys.version_info[1], 14), 1, -1):
                for platform_ in platforms:
                    yield Tag(f"cp3{minor}", "abi3", platform_)
        for platform_ in platforms:
            yield Tag(interpreter, abi, platform_)
"""


def record_hash(data):
    digest = hashlib.sha256(data).digest()
    return "sha256=" + base64.urlsafe_b64encode(digest).rstrip(b"=").decode()


def main():
    out_dir = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / "target" / "wheels"
    bundled = resources.files("ensurepip") / "_bundled"
    sources = [entry for entry in bundled.iterdir() if entry.name.startswith("pip-")]
    if len(sources) != 1 or sources[0].name not in PIP_BUNDLES:
        found = ", ".join(sorted(entry.name for entry in sources)) or "none"
        sys.exit(
            f"build_pip_wheel: found {found}; expected exactly one reviewed bundle "
            f"({', '.join(PIP_BUNDLES)}); re-check the generic_tags patch before adding a version"
        )
    (source,) = sources
    record_name = PIP_BUNDLES[source.name]
    out_dir.mkdir(parents=True, exist_ok=True)
    target = out_dir / source.name
    with resources.as_file(source) as source_path, zipfile.ZipFile(source_path) as wheel:
        members = {info.filename: (info, wheel.read(info)) for info in wheel.infolist()}
    info, text = members[TAGS]
    text = text.decode()
    if text.count(OLD) != 1:
        sys.exit(f"build_pip_wheel: {TAGS} in {source.name} no longer has the generic_tags loop")
    patched = text.replace(OLD, NEW).encode()
    members[TAGS] = (info, patched)
    record_info, record = members[record_name]
    lines = record.decode().splitlines()
    entries = [i for i, line in enumerate(lines) if line.startswith(TAGS + ",")]
    if len(entries) != 1:
        sys.exit(f"build_pip_wheel: expected exactly one {TAGS} entry in {record_name}")
    lines[entries[0]] = f"{TAGS},{record_hash(patched)},{len(patched)}"
    members[record_name] = (record_info, ("\n".join(lines) + "\n").encode())
    temporary = target.with_suffix(".tmp")
    with zipfile.ZipFile(temporary, "w", zipfile.ZIP_DEFLATED) as wheel:
        for info, data in members.values():
            wheel.writestr(info, data)
    temporary.replace(target)
    print(target)


if __name__ == "__main__":
    main()
