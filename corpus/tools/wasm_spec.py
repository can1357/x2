"""Run the official WebAssembly testsuite's ``.wast`` scripts against x2's ``wasm`` crate.

Usage: wasm_spec.py [WAST ...] [--target TRIPLE] [--jobs N] [--timeout S] [--list-failures]

WAST names a top-level script of the testsuite (``simd_lane``, ``i32``, ``simd_lane.wast``) or
a ``.wast`` file path; the default is every top-level ``simd_*.wast``. The testsuite is pinned at
``REV`` (the last revision whose top-level scripts are WebAssembly 2.0: later ones add 3.0
features) and fetched on first use (one tarball from GitHub) into
``target/corpus-cache/wasm-testsuite/REV``.

Each script is converted once with ``wasm-tools json-from-wast`` (cached per ``wasm-tools``
version), the ``wast`` example of the ``wasm`` crate is built in release mode (for ``--target``
when given: ``x86_64-apple-darwin`` runs under Rosetta) and runs every script in its own
process, so a crash costs only that script's remaining commands. Every command of a script
counts once: passed, failed (with the reason), or skipped (malformed text modules the converter
cannot encode). Exits with status 1 when any command failed.
"""

import argparse
import concurrent.futures
import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
from dataclasses import dataclass, field
from pathlib import Path

import corpus_cache
import oracle

REV = "a8101597d3c3c660086c3cd1eedee608ff18d3c3"
TARBALL = f"https://codeload.github.com/WebAssembly/testsuite/tar.gz/{REV}"
CACHE = oracle.ROOT / "target" / "corpus-cache" / "wasm-testsuite" / REV
WASM_TOOLS = "wasm-tools"


@dataclass
class Result:
    """The outcome of one script."""

    passed: int = 0
    failed: int = 0
    skipped: int = 0
    # `line command: reason` of every failed command, in script order.
    failures: list[str] = field(default_factory=list)


def fetch() -> Path:
    """The directory holding the testsuite's top-level ``.wast`` scripts at ``REV``, fetched once."""
    marker = CACHE / ".complete"
    if marker.exists():
        return CACHE
    print(f"fetching WebAssembly/testsuite {REV[:12]} …", file=sys.stderr)
    tarball = corpus_cache.fetch(TARBALL, CACHE.parent / f"{REV}.tar.gz")
    with tarfile.open(fileobj=io.BytesIO(tarball.read_bytes()), mode="r:gz") as archive:
        for member in archive:
            parts = member.name.split("/")
            if len(parts) == 2 and parts[1].endswith(".wast") and member.isfile():
                source = archive.extractfile(member)
                if source is not None:
                    corpus_cache.save(CACHE / parts[1], source.read())
    marker.write_text(REV)
    tarball.unlink()
    return CACHE


def resolve(names: list[str], suite: Path) -> list[Path]:
    """The scripts ``names`` select (default: every top-level ``simd_*.wast``)."""
    if not names:
        return sorted(suite.glob("simd_*.wast"))
    scripts = []
    for name in names:
        path = Path(name)
        if path.suffix == ".wast" and path.is_file():
            scripts.append(path.resolve())
            continue
        script = suite / (name if name.endswith(".wast") else f"{name}.wast")
        if not script.is_file():
            oracle.die(f"no testsuite script {script.name} at {REV[:12]}")
        scripts.append(script)
    return scripts


def tool_version() -> str:
    """``wasm-tools``'s version, which keys the conversion cache."""
    if shutil.which(WASM_TOOLS) is None:
        oracle.die("`wasm-tools` is not on PATH (install it with `cargo install wasm-tools` or Homebrew)")
    done = subprocess.run([WASM_TOOLS, "--version"], capture_output=True, text=True, check=True)
    return done.stdout.split()[-1]


def convert(script: Path, version: str) -> Path:
    """The JSON command file of ``script`` (its modules beside it), converted once."""
    local = hashlib.sha256(str(script.parent).encode()).hexdigest()[:16]
    base = CACHE if script.parent == CACHE else CACHE / "local" / local
    target = base / f"json-{version}" / script.stem
    output = target / f"{script.stem}.json"
    if output.is_file():
        return output
    target.parent.mkdir(parents=True, exist_ok=True)
    # Converted into a staging directory, then renamed: a cached directory is always complete.
    with tempfile.TemporaryDirectory(dir=target.parent) as staging_name:
        staging = Path(staging_name) / script.stem
        staging.mkdir()
        done = subprocess.run(
            [WASM_TOOLS, "json-from-wast", str(script), "-o", str(staging / output.name), "--wasm-dir", str(staging)],
            capture_output=True, text=True, check=False)
        if done.returncode != 0:
            oracle.die(f"wasm-tools json-from-wast {script.name} failed:\n{done.stderr.strip()}")
        shutil.rmtree(target, ignore_errors=True)
        staging.rename(target)
    return output


def build(target: str | None) -> Path:
    """The release ``wast`` example of the ``wasm`` crate, built for ``target`` (default: host)."""
    command = ["cargo", "build", "-p", "wasm", "--release", "--example", "wast", "--message-format=json-render-diagnostics"]
    if target:
        command += ["--target", target]
    done = subprocess.run(command, cwd=oracle.ROOT, stdout=subprocess.PIPE, text=True, check=False)
    if done.returncode != 0:
        oracle.die("building the `wast` example failed")
    messages = [json.loads(line) for line in done.stdout.splitlines()]
    executable = next((message["executable"] for message in messages
                       if message.get("reason") == "compiler-artifact" and message.get("target", {}).get("name") == "wast"),
                      None)
    if executable is None:
        oracle.die("cargo did not report the `wast` executable")
    return Path(executable)


def run_script(runner: Path, commands: Path, timeout: float) -> Result:
    """Runs one converted script; a crash or timeout fails every command it did not finish."""
    total = len(json.loads(commands.read_text(encoding="utf-8"))["commands"])
    result = Result()
    try:
        done = subprocess.run([str(runner), str(commands)], capture_output=True, timeout=timeout, check=False)
        stdout, stderr, status = done.stdout, done.stderr, done.returncode
    except subprocess.TimeoutExpired as expired:
        stdout, stderr, status = expired.stdout or b"", expired.stderr or b"", None
    last_line = "0"
    finished = False
    for line in stdout.decode("utf-8", "replace").splitlines():
        kind, _, rest = line.partition(" ")
        if kind == "PASS":
            result.passed += 1
            last_line = rest
        elif kind == "FAIL":
            result.failed += 1
            result.failures.append(rest)
            last_line = rest.split(" ", 1)[0]
        elif kind == "SKIP":
            result.skipped += 1
            last_line = rest.split(" ", 1)[0]
        elif kind == "DONE":
            finished = True
    if not finished:
        remaining = total - result.passed - result.failed - result.skipped
        how = "timed out" if status is None else f"crashed (exit status {status})"
        tail = " | ".join(stderr.decode("utf-8", "replace").strip().splitlines()[-3:])
        result.failed += remaining
        result.failures.append(f"after line {last_line}: runner {how}; {remaining} commands not run. {tail}".rstrip())
    return result


def main() -> None:
    oracle.ensure()
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("scripts", nargs="*", metavar="WAST", help="testsuite script names or .wast paths (default: simd_*)")
    parser.add_argument("--target", help="Rust target triple to build and run the runner for")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    parser.add_argument("--timeout", type=float, default=600.0, help="seconds per script")
    parser.add_argument("--list-failures", action="store_true", help="print every failing command")
    args = parser.parse_args()
    suite = fetch()
    scripts = resolve(args.scripts, suite)
    version = tool_version()
    converted = [convert(script, version) for script in scripts]
    runner = build(args.target)
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        results = list(pool.map(lambda commands: run_script(runner, commands, args.timeout), converted))
    print(f"WebAssembly/testsuite {REV[:12]} on {args.target or 'host'} (wasm-tools {version})")
    print(f"{'script':<34} {'pass':>6} {'fail':>6} {'skip':>6}")
    total = Result()
    for script, result in zip(scripts, results):
        print(f"{script.stem:<34} {result.passed:>6} {result.failed:>6} {result.skipped:>6}")
        failures = result.failures if args.list_failures else result.failures[:1]
        for failure in failures:
            print(f"    FAIL {script.stem}.wast:{failure}")
        total.passed += result.passed
        total.failed += result.failed
        total.skipped += result.skipped
    print(f"{'total':<34} {total.passed:>6} {total.failed:>6} {total.skipped:>6}")
    sys.exit(1 if total.failed else 0)


if __name__ == "__main__":
    main()
