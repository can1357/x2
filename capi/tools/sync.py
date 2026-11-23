"""Keep capi/include equal to CPython 3.15.2's Include/ plus the recorded patch set capi/PATCHES.

capi/include holds the public and cpython/ headers of the pinned CPython (no internal/), each
either pristine or patched; the patches are the unified diffs in capi/PATCHES (paths
a/<file> and b/<file>, relative to Include/).  Lines starting with `#` before a file's diff
are notes about that file and survive --record.  pyconfig.h is local (CPython generates it at
configure time) and is not part of the patch set; neither are x2's own headers, which have no
CPython counterpart (cpython/x2exec.h, ADR 0179).

The pristine headers are read from the running interpreter's installation
(sysconfig include path), which must be CPython 3.15.2: run this tool with the oracle
(`cargo x capi-sync` does).

Usage:
  sync.py            rebuild capi/include from the pristine headers and capi/PATCHES
                     (creates missing files, refuses to overwrite files that differ unless
                     --force)
  sync.py --force    rebuild, overwriting differing files and removing stale ones
  sync.py --check    exit 1 if capi/include differs from pristine + PATCHES
  sync.py --record   rewrite capi/PATCHES from the current capi/include (edit headers, then
                     record)

Stdlib only; deterministic output; patches apply strictly (exact context, no fuzz).
"""

import argparse
import difflib
import os
import re
import sys
import sysconfig
from pathlib import Path

PIN = "3.15.2"
ROOT = Path(__file__).resolve().parents[2]
AREA = ROOT / "capi" / "include"
PATCHES = ROOT / "capi" / "PATCHES"
LOCAL_FILES = {"pyconfig.h", "cpython/x2exec.h"}
HEADER = "# capi/include patches against CPython v3.15.2 Include/ (capi/tools/sync.py --record).\n"
ENC = "latin-1"


def die(message):
    print(f"capi-sync: error: {message}", file=sys.stderr)
    sys.exit(2)


def pristine_dir():
    """The pinned CPython's installed Include/ tree, version-checked."""
    include = Path(sysconfig.get_path("include"))
    level = include / "patchlevel.h"
    try:
        text = level.read_text(encoding=ENC)
    except OSError as error:
        die(f"cannot read {level}: {error}")
    match = re.search(r'#define PY_VERSION\s+"([^"]+)"', text)
    if not match or match.group(1) != PIN:
        die(f"{include} is CPython {match.group(1) if match else '?'}, expected {PIN}; run with the oracle")
    return include


def pristine_files(include):
    """{relative path: text} of the public and cpython/ headers."""
    files = {}
    for path in sorted(include.rglob("*.h")):
        rel = path.relative_to(include).as_posix()
        if rel.startswith("internal/") or rel in LOCAL_FILES:
            continue
        files[rel] = path.read_text(encoding=ENC)
    return files


def area_files():
    files = {}
    for path in sorted(AREA.rglob("*.h")):
        rel = path.relative_to(AREA).as_posix()
        if rel in LOCAL_FILES:
            continue
        files[rel] = path.read_text(encoding=ENC)
    return files


def parse_patches(text):
    """[(path, notes, [hunk])] from PATCHES; a hunk is (old_start, old_lines, new_lines)."""
    entries = []
    lines = text.splitlines(keepends=True)
    i = 0
    notes = []
    while i < len(lines):
        line = lines[i]
        if line.startswith("--- a/"):
            path = line[len("--- a/"):].rstrip("\n")
            if i + 1 >= len(lines) or lines[i + 1].rstrip("\n") != f"+++ b/{path}":
                die(f"PATCHES: expected '+++ b/{path}' after line {i + 1}")
            i += 2
            hunks = []
            while i < len(lines) and lines[i].startswith("@@"):
                match = re.match(r"@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@", lines[i])
                if not match:
                    die(f"PATCHES: bad hunk header at line {i + 1}")
                old_count = int(match.group(2) or "1")
                new_count = int(match.group(4) or "1")
                start = int(match.group(1))
                i += 1
                old, new = [], []
                while (len(old) < old_count or len(new) < new_count) and i < len(lines):
                    body = lines[i]
                    tag, content = body[:1], body[1:]
                    if tag == " ":
                        old.append(content)
                        new.append(content)
                    elif tag == "-":
                        old.append(content)
                    elif tag == "+":
                        new.append(content)
                    else:
                        die(f"PATCHES: bad hunk line {i + 1}: {body!r}")
                    i += 1
                if len(old) != old_count or len(new) != new_count:
                    die(f"PATCHES: hunk at line {i} of {path} has the wrong length")
                hunks.append((start, old, new))
            entries.append((path, notes, hunks))
            notes = []
        elif line.startswith("#"):
            if not (line == HEADER and not entries and not notes):
                notes.append(line)
            i += 1
        elif line.strip() == "":
            i += 1
        else:
            die(f"PATCHES: unexpected line {i + 1}: {line!r}")
    return entries


def apply(text, hunks, path):
    lines = text.splitlines(keepends=True)
    out = []
    position = 0
    for start, old, new in hunks:
        index = start - 1 if old else start
        if lines[index:index + len(old)] != old:
            die(f"PATCHES: hunk at line {start} of {path} does not apply")
        out.extend(lines[position:index])
        out.extend(new)
        position = index + len(old)
    out.extend(lines[position:])
    return "".join(out)


def expected_files(pristine, entries):
    files = dict(pristine)
    for path, _notes, hunks in entries:
        if path not in files:
            die(f"PATCHES: {path} is not a pinned header")
        files[path] = apply(files[path], hunks, path)
    return files


def record(pristine, current, old_entries):
    notes = {path: entry_notes for path, entry_notes, _ in old_entries}
    chunks = [HEADER]
    for path in sorted(current):
        if path not in pristine:
            die(f"{path} is not a pinned header (only {', '.join(sorted(LOCAL_FILES))} may be local)")
        if current[path] == pristine[path]:
            continue
        diff = list(difflib.unified_diff(
            pristine[path].splitlines(keepends=True), current[path].splitlines(keepends=True),
            f"a/{path}", f"b/{path}", n=3))
        if any(not line.endswith("\n") for line in diff):
            die(f"{path}: every header must end with a newline")
        chunks.append("\n")
        chunks.extend(notes.get(path, []))
        chunks.append(f"--- a/{path}\n+++ b/{path}\n")
        chunks.extend(diff[2:])
    missing = sorted(set(pristine) - set(current))
    if missing:
        die("missing pinned headers: " + ", ".join(missing))
    PATCHES.write_text("".join(chunks), encoding=ENC)
    changed = sum(1 for path in current if current[path] != pristine[path])
    print(f"capi-sync: recorded {changed} patched headers in {PATCHES.relative_to(ROOT)}")


def main():
    parser = argparse.ArgumentParser(description="Sync capi/include with CPython 3.15.2 + capi/PATCHES.")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true")
    mode.add_argument("--record", action="store_true")
    mode.add_argument("--force", action="store_true")
    args = parser.parse_args()
    pristine = pristine_files(pristine_dir())
    entries = parse_patches(PATCHES.read_text(encoding=ENC)) if PATCHES.exists() else []
    if args.record:
        record(pristine, area_files(), entries)
        return 0
    expected = expected_files(pristine, entries)
    current = area_files()
    problems = []
    for path in sorted(expected):
        if path not in current:
            problems.append(f"missing {path}")
        elif current[path] != expected[path]:
            problems.append(f"differs {path}")
    for path in sorted(set(current) - set(expected)):
        problems.append(f"stale {path}")
    for name in sorted(LOCAL_FILES):
        if not (AREA / name).is_file():
            problems.append(f"missing local {name}")
    if args.check:
        for problem in problems:
            print(f"capi-sync: {problem}")
        print(f"capi-sync: {len(expected)} pinned headers, {len(entries)} patched, "
              f"{len(problems)} problems")
        return 1 if problems else 0
    written = 0
    for path in sorted(expected):
        target = AREA / path
        if path in current and current[path] != expected[path] and not args.force:
            die(f"{path} differs from pristine + PATCHES (record it or use --force)")
        if current.get(path) != expected[path]:
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(expected[path], encoding=ENC)
            written += 1
    for path in sorted(set(current) - set(expected)):
        if not args.force:
            die(f"{path} is stale (use --force to remove it)")
        os.remove(AREA / path)
    print(f"capi-sync: wrote {written} headers")
    return 0


if __name__ == "__main__":
    sys.exit(main())
