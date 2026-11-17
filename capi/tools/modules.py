"""Record or check the x2 changes to the CPython C modules vendored under capi/modules (ADR 0082).

capi/modules holds files of CPython 3.15.2's Modules/ directory, at the same relative paths, plus
x2's replacement internal headers in capi/modules/shim/.  This tool compares the vendored files
with a CPython 3.15.2 source tree (the python.org tarball, unpacked):

  modules.py record SOURCE   renumber, then rewrite capi/modules/PATCHES
  modules.py check SOURCE    exit 1 if PATCHES or a file's numbering is out of date

`record` first gives every changed `.c` file `#line` directives after its changed regions, so the
lines after a change keep CPython's numbers: `__LINE__` reaches error messages such as OpenSSL's
`(_ssl.c:NNNN)`.  PATCHES is the unified diff from the pristine files to capi/modules; files
without changes are left out, shim/ is never compared.
"""

import argparse
import difflib
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MODULES = ROOT / "capi" / "modules"
PATCHES = MODULES / "PATCHES"
MARK = "  /* x2: CPython's line numbering */"
VERSION = "3.15.2"
# An unchanged run shorter than this inside a changed region gets no directive of its own.
MIN_RUN = 4


def vendored() -> list[Path]:
    """The vendored CPython files, relative to capi/modules, sorted."""
    return sorted(
        path.relative_to(MODULES)
        for path in MODULES.rglob("*")
        if path.is_file() and path.suffix in {".c", ".h"} and path.parts[len(MODULES.parts)] != "shim"
    )


def pristine(source: Path, relative: Path) -> list[str]:
    """The lines of `relative` in the CPython tree; exits when the file is missing."""
    path = source / "Modules" / relative
    if not path.is_file():
        sys.exit(f"modules: {relative} is not in {source / 'Modules'}")
    return path.read_text().splitlines(keepends=True)


def renumbered(original: list[str], patched: list[str]) -> list[str]:
    """`patched` without x2's old directives, with a `#line` before each unchanged run that the
    changes shifted."""
    patched = [line for line in patched if not line.rstrip("\n").endswith(MARK)]
    matcher = difflib.SequenceMatcher(a=original, b=patched, autojunk=False)
    lines: list[str] = []
    number = 1  # the number the compiler gives the next line of `lines`
    for tag, i1, _i2, j1, j2 in matcher.get_opcodes():
        chunk = patched[j1:j2]
        if tag == "equal" and len(chunk) >= MIN_RUN and number != i1 + 1:
            lines.append(f"#line {i1 + 1}{MARK}\n")
            number = i1 + 1
        lines.extend(chunk)
        number += len(chunk)
    return lines


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("action", choices=["record", "check"])
    parser.add_argument("source", type=Path, help="an unpacked CPython 3.15.2 source tree")
    args = parser.parse_args()
    patchlevel = (args.source / "Include" / "patchlevel.h").read_text()
    if f'#define PY_VERSION              "{VERSION}"' not in patchlevel:
        sys.exit(f"modules: {args.source} is not CPython {VERSION}")
    stale = []
    diff = ["# capi/modules patches against CPython v3.15.2 Modules/ (capi/tools/modules.py record).\n"]
    for relative in vendored():
        original = pristine(args.source, relative)
        current = (MODULES / relative).read_text().splitlines(keepends=True)
        if relative.suffix == ".c" and current != original:
            fixed = renumbered(original, current)
            if fixed != current:
                if args.action == "record":
                    (MODULES / relative).write_text("".join(fixed))
                else:
                    stale.append(f"{relative} (#line directives)")
                current = fixed
        if current != original:
            diff.append("\n")
            diff.extend(difflib.unified_diff(original, current, f"a/{relative}", f"b/{relative}"))
    text = "".join(diff)
    if args.action == "record":
        PATCHES.write_text(text)
        print(f"modules: wrote {PATCHES.relative_to(ROOT)}")
        return 0
    if not PATCHES.is_file() or PATCHES.read_text() != text:
        stale.append("PATCHES")
    for item in stale:
        print(f"modules: out of date: {item}")
    return 1 if stale else 0


if __name__ == "__main__":
    sys.exit(main())
