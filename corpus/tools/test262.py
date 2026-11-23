"""Run test262's ECMAScript built-in tests under x2 (or bun, for the reference pass rate).

Usage: test262.py [CLASS ...] [--impl x2|bun] [--x2 PATH] [--bun PATH] [--filter TEXT]
                  [--jobs N] [--timeout S] [--json PATH] [--list-failures]

CLASS is a built-in class group (default: all of ``GROUPS``): its test262 directories run and
their pass counts are reported per directory and per class. test262 is pinned at ``REV`` and
fetched on first use (one tarball from GitHub) into ``target/corpus-cache/test262/REV``.

Each test file is composed the way test262's own runners do: ``harness/assert.js`` and
``harness/sta.js``, ``harness/doneprintHandle.js`` for ``async`` tests, then the files its
``includes`` list, then the test (prefixed by ``"use strict";`` when its flags say
``onlyStrict``); ``raw`` tests run unchanged and ``module`` tests run as ``.mjs`` files. A test
passes when the process exits 0 (and an ``async`` test printed ``Test262:AsyncTestComplete``),
or, for a ``negative`` test, when it fails naming the expected error type. Each test runs once,
in its default mode (sloppy unless ``onlyStrict``), not in both modes.

The summary and, with ``--json``, every failing test's path and output tail are printed;
``--impl bun`` gives the ceiling the same runner reaches with Bun 1.4.4.
"""

import argparse
import concurrent.futures
import io
import json
import os
import re
import subprocess
import sys
import tarfile
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from urllib.request import urlopen

import oracle

REV = "ebf6ae620a0f292b4845cd4099cb9096735e64ae"
TARBALL = f"https://codeload.github.com/tc39/test262/tar.gz/{REV}"
CACHE = oracle.ROOT / "target" / "corpus-cache" / "test262" / REV
# Each class group and the test262 directories (under `test/built-ins/`) that cover it.
GROUPS = {
    "Object": ["Object"],
    "String": ["String"],
    "Symbol": ["Symbol"],
    "Array": ["Array"],
    "WeakRef": ["WeakRef"],
    "FinalizationRegistry": ["FinalizationRegistry"],
    "Error": ["Error", "NativeErrors", "AggregateError"],
}
FRONTMATTER = re.compile(r"/\*---(.*?)---\*/", re.S)


@dataclass
class Meta:
    """The parts of a test's YAML frontmatter the runner needs."""

    includes: list[str] = field(default_factory=list)
    flags: list[str] = field(default_factory=list)
    negative_type: str | None = None


def _list_value(text: str, key: str) -> list[str]:
    """A YAML list under `key`, inline (`[a, b]`) or as `- item` lines."""
    inline = re.search(rf"^\s*{key}:\s*\[(.*?)\]", text, re.M)
    if inline:
        return [item.strip() for item in inline.group(1).split(",") if item.strip()]
    block = re.search(rf"^\s*{key}:\s*\n((?:\s+-\s*.*\n?)+)", text, re.M)
    if block:
        return [line.strip()[1:].strip() for line in block.group(1).splitlines() if line.strip().startswith("-")]
    return []


def parse_meta(source: str) -> Meta:
    """The frontmatter of a test file."""
    found = FRONTMATTER.search(source)
    if not found:
        return Meta()
    text = found.group(1)
    negative = re.search(r"^\s*negative:\s*\n(?:\s+\w+:.*\n)*?\s+type:\s*(\w+)", text, re.M)
    return Meta(
        includes=_list_value(text, "includes"),
        flags=_list_value(text, "flags"),
        negative_type=negative.group(1) if negative else None,
    )


def fetch() -> Path:
    """The extracted test262 checkout at `REV` (harness and built-in tests), fetched once."""
    marker = CACHE / ".complete"
    if marker.exists():
        return CACHE
    print(f"fetching test262 {REV[:12]} …", file=sys.stderr)
    with urlopen(TARBALL, timeout=120) as response:
        data = response.read()
    CACHE.mkdir(parents=True, exist_ok=True)
    # Members in archive order: each is read while the decompressor is at it.
    with tarfile.open(fileobj=io.BytesIO(data), mode="r|gz") as archive:
        for member in archive:
            parts = member.name.split("/", 1)
            if len(parts) < 2 or not (parts[1].startswith("harness/") or parts[1].startswith("test/built-ins/")):
                continue
            if not member.isfile():
                continue
            target = CACHE / parts[1]
            target.parent.mkdir(parents=True, exist_ok=True)
            source = archive.extractfile(member)
            if source is not None:
                target.write_bytes(source.read())
    marker.write_text(REV)
    return CACHE


def compose(root: Path, test: Path, meta: Meta) -> str:
    """The program test262 specifies for `test`: harness, includes and the test source."""
    source = test.read_text(encoding="utf-8")
    if "raw" in meta.flags:
        return source
    harness = ["assert.js", "sta.js"]
    if "async" in meta.flags:
        harness.append("doneprintHandle.js")
    harness += [name for name in meta.includes if name not in harness]
    parts = [(root / "harness" / name).read_text(encoding="utf-8") for name in harness]
    prefix = '"use strict";\n' if "onlyStrict" in meta.flags else ""
    return prefix + "\n".join(parts) + "\n" + source


def run_one(command: list[str], root: Path, test: Path, scratch: Path, timeout: float) -> tuple[bool, str]:
    """Whether `test` passes under `command`, and the tail of its output when it does not."""
    source = test.read_text(encoding="utf-8")
    meta = parse_meta(source)
    suffix = ".mjs" if "module" in meta.flags else ".js"
    program = scratch / (test.relative_to(root).as_posix().replace("/", "__") + suffix)
    program.write_text(compose(root, test, meta), encoding="utf-8")
    try:
        done = subprocess.run([*command, str(program)], cwd=scratch, env=oracle.child_env(),
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout, check=False)
    except subprocess.TimeoutExpired:
        return False, "timeout"
    finally:
        program.unlink(missing_ok=True)
    out = done.stdout.decode("utf-8", "replace")
    err = done.stderr.decode("utf-8", "replace")
    if meta.negative_type:
        passed = done.returncode != 0 and meta.negative_type in (out + err)
    elif "async" in meta.flags:
        passed = done.returncode == 0 and "Test262:AsyncTestComplete" in out
    else:
        passed = done.returncode == 0
    return passed, "" if passed else (out + err)[-600:]


def failure_line(output: str) -> str:
    """The line of a failing test's output that names its error."""
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    for line in reversed(lines):
        if re.search(r"\b\w*(Error|Exception)\b", line):
            return line
    return lines[-1] if lines else ""


def main() -> None:
    oracle.ensure()
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("classes", nargs="*", help=f"class groups (default: {', '.join(GROUPS)})")
    parser.add_argument("--impl", choices=["x2", "bun"], default="x2")
    parser.add_argument("--x2", default=str(oracle.ROOT / "target" / "release" / "x2"))
    parser.add_argument("--bun", default="bun")
    parser.add_argument("--filter", default="", help="only tests whose path contains TEXT")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    parser.add_argument("--timeout", type=float, default=20.0)
    parser.add_argument("--json", help="write every result to this file")
    parser.add_argument("--list-failures", action="store_true", help="print each failing test")
    args = parser.parse_args()
    unknown = [name for name in args.classes if name not in GROUPS]
    if unknown:
        oracle.die(f"unknown class group(s) {', '.join(unknown)}; known: {', '.join(GROUPS)}")
    groups = args.classes or list(GROUPS)
    root = fetch()
    command = [str(Path(args.x2).resolve())] if args.impl == "x2" else [args.bun]
    tests: list[tuple[str, str, Path]] = []
    for group in groups:
        for directory in GROUPS[group]:
            base = root / "test" / "built-ins" / directory
            for test in sorted(base.rglob("*.js")):
                if test.name.endswith("_FIXTURE.js") or args.filter not in test.as_posix():
                    continue
                tests.append((group, directory, test))
    results: dict[str, tuple[bool, str]] = {}
    with tempfile.TemporaryDirectory(prefix="test262-") as scratch_name:
        scratch = Path(scratch_name)
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
            futures = {
                pool.submit(run_one, command, root, test, scratch, args.timeout): test for _, _, test in tests
            }
            for done, future in enumerate(concurrent.futures.as_completed(futures), 1):
                test = futures[future]
                results[test.relative_to(root).as_posix()] = future.result()
                if sys.stderr.isatty():
                    print(f"\r{done}/{len(tests)}", end="", file=sys.stderr)
    if sys.stderr.isatty():
        print(file=sys.stderr)
    print(f"test262 {REV[:12]} under {args.impl} ({' '.join(command)})")
    print(f"{'class':<22} {'directory':<16} {'pass':>6} {'total':>6} {'rate':>7}")
    for group in groups:
        group_pass = group_total = 0
        for directory in GROUPS[group]:
            rows = [results[test.relative_to(root).as_posix()] for g, d, test in tests if g == group and d == directory]
            passed = sum(1 for ok, _ in rows if ok)
            group_pass += passed
            group_total += len(rows)
            if len(GROUPS[group]) > 1:
                print(f"{'':<22} {directory:<16} {passed:>6} {len(rows):>6} {passed / max(len(rows), 1):>7.1%}")
        print(f"{group:<22} {'(all)':<16} {group_pass:>6} {group_total:>6} {group_pass / max(group_total, 1):>7.1%}")
    if args.list_failures:
        for path, (ok, tail) in sorted(results.items()):
            if not ok:
                print(f"FAIL {path}\n    {failure_line(tail)}")
    if args.json:
        Path(args.json).write_text(json.dumps(
            {path: {"pass": ok, "output": tail} for path, (ok, tail) in sorted(results.items())}, indent=1))


if __name__ == "__main__":
    main()
