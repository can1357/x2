#!/usr/bin/env python3
"""Regenerate `crates/cli/startup-order/<target>.txt`, the start-up symbol order (ADR 0212).

    python3 tools/startup_order/generate.py [--x2 target/release/x2] [--target TRIPLE]

Runs the given `x2` over start-up workloads (`--version`, empty and printing Python, JavaScript
and TypeScript scripts), then over the JIT workloads `workloads/jit.py` and `workloads/jit.js`
(a process's first hot loops: root and side traces recorded, optimized, assembled and
installed), each a fresh process under `trace.c`, which records every address at which execution
enters a code page. It maps the addresses to the functions containing them (`nm`) and writes
those functions in first-entry order: the start-up block, then what a first trace compile adds.
The linker places them first and contiguously in the text section (`crates/cli/build.rs`), so
start-up and the first compile touch fewer code pages.

The tracer sees a function only when it is entered from another page, so a callee that sat on
its caller's page goes unrecorded. Entries of the current list that the binary still defines and
whose page the run touched are kept, each placed after the first traced function on its page
(most likely its caller), so regenerating with a binary linked with the current list catches
those callees: run it twice after large changes. Symbols the
binary no longer defines are dropped; the linker ignores names it does not find, so a stale list
only places fewer functions.

Linux (x86-64 or aarch64, glibc; `cc` and `nm` on PATH): the same command, with the tracer
injected by LD_PRELOAD. From a Mac, through the build box (tools/remote.py):

    tools/remote.py cargo build --release -p cli
    tools/remote.py --pull crates/cli/startup-order/x86_64-unknown-linux-gnu.txt \\
        python3 tools/startup_order/generate.py --x2 target/release/x2

The build box's own Cargo configuration links with mold, which cannot order functions (the build
prints a warning). For a binary linked with the list, as the second, callee-catching run wants,
build with `RUSTFLAGS=-Zthreads=32`: it replaces that configuration's rustflags, `-fuse-ld=mold`
included, so its `clang` links with GNU ld.
"""

import argparse
import bisect
import os
import platform
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent

WORKLOADS = [
    ("--version",),
    ("-S", "empty.py"),
    ("empty.py",),
    ("hello.py",),
    ("empty.js",),
    ("hello.js",),
    ("hello.ts",),
    # After start-up: what the first trace compiles add.
    (str(HERE / "workloads/jit.py"),),
    (str(HERE / "workloads/jit.js"),),
]
SOURCES = {
    "empty.py": "",
    "hello.py": "import sys\nprint('hello', sys.argv)\n",
    "empty.js": "",
    "hello.js": "console.log('hello', process.argv.length);\n",
    "hello.ts": "const n: number = process.argv.length;\nconsole.log(`hello ${n}`);\n",
}


def host_target():
    machine = platform.machine()
    arch = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64", "AMD64": "x86_64"}[machine]
    if sys.platform == "darwin":
        return f"{arch}-apple-darwin"
    if sys.platform.startswith("linux"):
        return f"{arch}-unknown-linux-gnu"
    sys.exit("generate.py: macOS and Linux only")


def build_tracer(work):
    library = work / ("trace.dylib" if sys.platform == "darwin" else "trace.so")
    command = [os.environ.get("CC", "cc"), "-O2", "-shared", "-fPIC", str(HERE / "trace.c"), "-o", str(library)]
    if sys.platform != "darwin":
        command.append("-ldl")
    subprocess.run(command, check=True)
    return library


def text_symbols(x2):
    """Sorted (address, name) of the binary's defined code symbols."""
    listing = subprocess.run(["nm", "-n", "--defined-only", str(x2)], check=True,
                             capture_output=True, text=True).stdout
    symbols = []
    for line in listing.splitlines():
        parts = line.split()
        if len(parts) != 3 or parts[1] not in "tT":
            continue
        name = parts[2]
        # Assembler-local labels (`ltmp0`, `.L…`) are not order-file names.
        if name.startswith(("ltmp", ".L", "l_")):
            continue
        symbols.append((int(parts[0], 16), name))
    return symbols


def trace(x2, library, work):
    """Entry addresses of every workload, in order, first occurrence only."""
    variable = "DYLD_INSERT_LIBRARIES" if sys.platform == "darwin" else "LD_PRELOAD"
    for name, text in SOURCES.items():
        (work / name).write_text(text)
    seen, ordered = set(), []
    for number, arguments in enumerate(WORKLOADS):
        out = work / f"trace-{number}.txt"
        env = {k: v for k, v in os.environ.items() if not k.startswith(("PYTHON", "X2_"))}
        env.update({variable: str(library), "X2_TRACE_OUT": str(out)})
        result = subprocess.run([str(x2), *arguments], cwd=work, env=env, timeout=600,
                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        if result.returncode != 0:
            sys.exit(f"generate.py: `x2 {' '.join(arguments)}` under the tracer exited "
                     f"{result.returncode}:\n{result.stderr}")
        for line in out.read_text().split():
            address = int(line, 16)
            if address not in seen:
                seen.add(address)
                ordered.append(address)
    return ordered


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--x2", type=Path, default=ROOT / "target/release/x2")
    parser.add_argument("--target", default=host_target())
    args = parser.parse_args()
    x2 = args.x2.resolve()
    destination = ROOT / "crates/cli/startup-order" / f"{args.target}.txt"
    symbols = text_symbols(x2)
    starts = [address for address, _ in symbols]
    page = os.sysconf("SC_PAGESIZE")

    def owner(address):
        index = bisect.bisect_right(starts, address) - 1
        return symbols[index][1] if index >= 0 else None

    with tempfile.TemporaryDirectory(prefix="x2-startup-order-") as directory:
        work = Path(directory)
        entries = trace(x2, build_tracer(work), work)
    touched = {address // page for address in entries}
    order, chosen = [], set()
    for address in entries:
        name = owner(address)
        if name and name not in chosen:
            chosen.add(name)
            order.append(name)
    traced = len(order)
    # The current list's entries the run did not see enter but whose page it touched, each after
    # the first traced function on that page.
    address_of = {name: address for address, name in symbols}
    kept_after = {}
    if destination.exists():
        first_on_page = {}
        for name in order:
            first_on_page.setdefault(address_of[name] // page, name)
        for line in destination.read_text().splitlines():
            name = line.strip()
            if not name or name.startswith("#") or name in chosen:
                continue
            address = address_of.get(name)
            if address is not None and address // page in first_on_page:
                chosen.add(name)
                kept_after.setdefault(first_on_page[address // page], []).append(name)
    order = [placed for name in order for placed in (name, *kept_after.get(name, ()))]
    destination.parent.mkdir(parents=True, exist_ok=True)
    header = (f"# Start-up symbol order for {args.target}: generated by "
              "tools/startup_order/generate.py (ADR 0212); do not edit.\n")
    destination.write_text(header + "".join(f"{name}\n" for name in order))
    print(f"{destination.relative_to(ROOT)}: {len(order)} functions ({traced} traced, "
          f"{len(order) - traced} kept), {len(touched)} code pages touched")


if __name__ == "__main__":
    main()
