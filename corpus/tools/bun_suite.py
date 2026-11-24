"""Bun's own test suite at the pinned Bun release: fetching, per-namespace manifests, xfail lists.

The suite is Bun 1.4.4 (tag ``bun-v1.4.4``, commit ``REV``), the reference of
docs/roadmap/bun-compat.md. Files are fetched once into ``target/corpus-cache/bun/<REV>/``,
which mirrors Bun's repository layout (``bunfig.toml``, ``tsconfig.base.json``, ``test/...``),
because Bun's tests run from the repository root: its ``bunfig.toml`` preloads
``test/preload.ts``, and ``test/tsconfig.json`` maps ``harness`` and ``_util/*``.

A namespace's manifest (``manifests/<namespace>.json`` in the cache) lists the test files of
its directories (Bun's test-file rule: a ``.test``/``_test``/``.spec``/``_spec`` stem with a
JavaScript extension), every other file under them as fixtures, and the shared support files
every Bun test needs. A ``node:`` namespace also borrows the Node tests Bun vendors in
``test/js/node/test/{parallel,sequential}`` whose file names match ``NODE_TESTS``, with Node's
``test/fixtures`` as their fixtures; they are plain scripts (``is_node_test``).
``corpus/bun/<namespace>.xfail`` (``:`` written as ``-``) lists expected failures, one
repository path per line with ``# <reason>: <detail>``; the reason must be one the roadmap
allows (``REASONS``).

The npm packages a namespace's files import (``test/package.json`` dependencies at its
versions, minus the names ``bun test`` aliases to ``bun:test``) are installed with ``bun
install`` (npm when that fails) into the cache's ``test/node_modules``, where Bun's CI has them
after installing ``test/``. Installing all of ``test/package.json`` is not done: it needs
Bun's whole repository (``file:../packages/...``, ``file:../node_modules/react``).

``python3 corpus/tools/bun_suite.py fetch [namespace ...]`` fetches without running anything;
``cargo x bun-compat`` (``bun_compat.py``) fetches what it needs itself.
"""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPException
from pathlib import Path
from urllib.parse import quote
from urllib.request import Request, urlopen

import oracle

REV = "38afee6c84fcf48c0edb2466aa4b27d287a59c30"
RAW = f"https://raw.githubusercontent.com/oven-sh/bun/{REV}"
TREES = "https://api.github.com/repos/oven-sh/bun/git/trees"
CACHE = oracle.ROOT / "target" / "corpus-cache" / "bun" / REV
XFAIL_DIR = oracle.CORPUS / "bun"

# Directories and files (under the repository root) whose files a namespace borrows.
NAMESPACES = {
    "bun:test": ["test/js/bun/test"],
    "node:events": ["test/js/node/events", "test/js/node/child_process/fixtures/child-process-echo-options.js"],
    "node:fs/promises": [],
    "node:stream": ["test/js/node/stream"],
    "node:net": ["test/js/node/net"],
    "node:http": ["test/js/node/http"],
}

# File names of the vendored Node tests (`NODE_TEST_DIRS`) a namespace borrows.
NODE_TESTS = {
    "node:events": re.compile(r"test-events?-"),
    "node:fs/promises": re.compile(r"test-fs-.*(?:promise|filehandle)"),
    "node:stream": re.compile(r"test-(stream|readable|writable|duplex|transform|passthrough)"),
    "node:net": re.compile(r"test-net-"),
    "node:http": re.compile(r"test-http[-.]"),
}
NODE_TEST_DIRS = ("test/js/node/test/parallel", "test/js/node/test/sequential")
NODE_FIXTURES = "test/js/node/test/fixtures"

# Files and directories every Bun test file needs: the runner configuration and preload, the
# shared harness and what it imports, the tsconfig `paths` that name them, and Node's
# `test/common` (vendored Node tests and some Bun tests load it).
SUPPORT = [
    "bunfig.toml",
    "bunfig.node-test.toml",
    "tsconfig.base.json",
    "test/bunfig.toml",
    "test/preload.ts",
    "test/harness.ts",
    "test/tsconfig.json",
    "test/package.json",
    "test/_util",
    "test/js/node/test/common",
    "test/js/node/harness.ts",
]

# The xfail reasons docs/roadmap/bun-compat.md allows; a missing feature is never one.
REASONS = {
    "jsc-internals": "checks JSC/Bun internals with no x2 meaning",
    "windows": "needs another platform",
    "bun-cli": "about the Bun CLI outside the runtime (bun install, bun create)",
}

# Bare specifiers `bun test` resolves to `bun:test` (Bun's `BUN_TEST_EXTRA_ALIAS_KVS`).
TEST_ALIASES = {"@jest/globals", "vitest"}
SPECIFIER = re.compile(r"""(?:\bfrom\s*|\bimport\s*\(?\s*|\brequire\s*\(\s*)["']([^"'./][^"']*)["']""")

TEST_SUFFIXES = (".test", "_test", ".spec", "_spec")
JS_EXTENSIONS = (".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs", ".mts", ".cts")


def _get(url: str) -> bytes:
    headers = {"User-Agent": "x2-bun-suite"}
    token = os.environ.get("GITHUB_TOKEN")
    if token and url.startswith("https://api.github.com/"):
        headers["Authorization"] = f"Bearer {token}"
    try:
        with urlopen(Request(url, headers=headers), timeout=120) as response:
            return response.read()
    except (OSError, HTTPException) as error:
        oracle.die(f"cannot fetch {url}: {error}")
        raise


def _save(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=path.parent) as staging:
        temporary = Path(staging) / path.name
        temporary.write_bytes(data)
        temporary.replace(path)


def tree() -> list[dict]:
    """Every blob and tree under ``test/`` at ``REV`` (path relative to the repository root),
    from the GitHub trees API, cached as ``tree-test.json``."""
    cached = CACHE / "tree-test.json"
    if not cached.is_file():
        root = json.loads(_get(f"{TREES}/{REV}"))
        test = next(entry for entry in root["tree"] if entry["path"] == "test")
        listing = json.loads(_get(f"{TREES}/{test['sha']}?recursive=1"))
        if listing.get("truncated"):
            oracle.die("the GitHub tree listing of test/ is truncated")
        entries = [{"path": f"test/{entry['path']}", "type": entry["type"], "size": entry.get("size", 0)}
                   for entry in listing["tree"]]
        _save(cached, json.dumps(entries).encode())
    return json.loads(cached.read_text(encoding="utf-8"))


def is_test_file(path: str) -> bool:
    """Bun's Scanner rule for a test file found by walking a directory."""
    name = path.rsplit("/", 1)[-1].lower()
    stem, dot, extension = name.rpartition(".")
    return bool(dot) and f".{extension}" in JS_EXTENSIONS and stem.endswith(TEST_SUFFIXES)


def is_node_test(path: str) -> bool:
    """Whether Bun's runner (scripts/runner.node.ts `isNodeTest`) runs ``path`` as a script
    rather than with ``bun test``."""
    return any(f"js/{directory}/" in path
               for directory in ("node/test/parallel", "node/test/sequential", "bun/test/parallel"))


def _under(path: str, directory: str) -> bool:
    return path == directory or path.startswith(directory + "/")


def manifest(namespace: str) -> dict:
    """``{"tests": [...], "fixtures": [...], "support": [...]}`` of repository paths for
    ``namespace``, cached in ``manifests/``."""
    if namespace not in NAMESPACES:
        oracle.die(f"unknown namespace {namespace!r}; known: {', '.join(NAMESPACES)}")
    cached = CACHE / "manifests" / f"{namespace.replace(':', '-')}.json"
    if cached.is_file():
        return json.loads(cached.read_text(encoding="utf-8"))
    blobs = [entry["path"] for entry in tree() if entry["type"] == "blob"]
    tests, fixtures = [], []
    node_tests = NODE_TESTS.get(namespace)
    for path in blobs:
        if any(_under(path, directory) for directory in NAMESPACES[namespace]):
            (tests if is_test_file(path) else fixtures).append(path)
        elif node_tests is not None:
            directory, _, name = path.rpartition("/")
            if directory in NODE_TEST_DIRS and node_tests.match(name) and name.endswith(JS_EXTENSIONS):
                tests.append(path)
            elif _under(path, NODE_FIXTURES):
                fixtures.append(path)
    support = []
    for item in SUPPORT:
        if not item.startswith("test/"):
            support.append(item)
            continue
        support.extend(path for path in blobs if _under(path, item))
    result = {"tests": sorted(tests), "fixtures": sorted(fixtures), "support": sorted(set(support))}
    _save(cached, json.dumps(result, indent=1).encode())
    return result


def fetch(namespace: str, jobs: int = 16) -> dict:
    """Downloads every file of ``namespace``'s manifest that is not cached yet; the manifest."""
    files = manifest(namespace)
    wanted = [path for group in ("tests", "fixtures", "support") for path in files[group]
              if not (CACHE / path).is_file()]

    def one(path: str) -> None:
        _save(CACHE / path, _get(f"{RAW}/{quote(path)}"))

    with ThreadPoolExecutor(jobs) as pool:
        list(pool.map(one, wanted))
    return files


def package_name(specifier: str) -> str:
    """The npm package a bare specifier names (`@scope/name/sub` → `@scope/name`)."""
    parts = specifier.split("/")
    return "/".join(parts[:2]) if specifier.startswith("@") else parts[0]


def install(files: dict) -> list[str]:
    """Installs, with npm, the ``test/package.json`` dependencies the namespace's files import
    into ``test/node_modules`` of the cache; the packages installed."""
    package_json = json.loads((CACHE / "test" / "package.json").read_text(encoding="utf-8"))
    versions = {**package_json.get("dependencies", {}), **package_json.get("devDependencies", {})}
    wanted: set[str] = set()
    for path in files["tests"] + files["fixtures"]:
        if not path.endswith(JS_EXTENSIONS):
            continue
        text = (CACHE / path).read_text(encoding="utf-8", errors="replace")
        for specifier in SPECIFIER.findall(text):
            name = package_name(specifier)
            if name in versions and name not in TEST_ALIASES and ":" not in name:
                wanted.add(name)
    modules = CACHE / "test" / "node_modules"
    marker = modules / ".x2-installed.json"
    done = set(json.loads(marker.read_text(encoding="utf-8"))) if marker.is_file() else set()
    missing = sorted(wanted - done)
    if missing:
        # One `node_modules` serves every namespace: keep what earlier installs put there.
        everything = sorted(wanted | done)
        with tempfile.TemporaryDirectory() as staging:
            manifest = {"private": True, "dependencies": {name: versions[name] for name in everything}}
            (Path(staging) / "package.json").write_text(json.dumps(manifest), encoding="utf-8")
            if not _install_with(_bun(), ["install", "--ignore-scripts"], staging):
                npm = shutil.which("npm")
                if npm is None or not _install_with(npm, ["install", "--no-audit", "--no-fund",
                                                          "--ignore-scripts", "--no-package-lock"], staging):
                    oracle.die(f"cannot install {', '.join(missing)} for Bun's tests (bun install and "
                               "npm install failed)")
            if modules.exists():
                shutil.rmtree(modules)
            shutil.move(str(Path(staging) / "node_modules"), str(modules))
        _save(marker, json.dumps(everything).encode())
    return sorted(wanted)


def _bun() -> str | None:
    """The `bun` executable: `BUN`, `~/.bun/bin/bun`, else `bun` on `PATH`."""
    for candidate in (os.environ.get("BUN"), str(Path.home() / ".bun" / "bin" / "bun"), shutil.which("bun")):
        if candidate and Path(candidate).is_file():
            return candidate
    return None


def _install_with(tool: str | None, args: list[str], cwd: str) -> bool:
    """Runs a package manager's install in ``cwd``; whether ``node_modules`` came out of it."""
    if tool is None:
        return False
    try:
        done = subprocess.run([tool, *args], cwd=cwd, capture_output=True, text=True, timeout=900,
                              check=False)
    except subprocess.TimeoutExpired:
        return False
    return done.returncode == 0 and (Path(cwd) / "node_modules").is_dir()


def xfail_path(namespace: str) -> Path:
    return XFAIL_DIR / f"{namespace.replace(':', '-')}.xfail"


def xfails(namespace: str) -> dict[str, str]:
    """``path → reason`` of ``corpus/bun/<namespace>.xfail``; dies on an entry without one of
    the allowed reasons."""
    path = xfail_path(namespace)
    entries: dict[str, str] = {}
    if not path.is_file():
        return entries
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        text, _, comment = line.partition("#")
        test = text.strip()
        if not test:
            continue
        reason = comment.strip()
        kind = reason.split(":", 1)[0].strip()
        if kind not in REASONS:
            oracle.die(f"{oracle.rel(path)}:{number}: {test} needs a reason, one of "
                       f"{', '.join(REASONS)} (`# <reason>: <detail>`)")
        entries[test] = reason
    return entries


def main() -> int:
    args = sys.argv[1:]
    if not args or args[0] != "fetch":
        print(__doc__, file=sys.stderr)
        return 2
    for namespace in args[1:] or list(NAMESPACES):
        files = fetch(namespace)
        packages = install(files)
        print(f"{namespace}: {len(files['tests'])} tests, {len(files['fixtures'])} fixtures, "
              f"{len(files['support'])} support files, npm packages {', '.join(packages) or 'none'} "
              f"in {oracle.rel(CACHE)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
