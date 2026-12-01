#!/usr/bin/env python3
"""Regenerate `crates/cli/startup-order/<target>.txt`, the start-up symbol order (ADR 0212).

    python3 tools/startup_order/generate.py [--x2 target/release/x2] [--target TRIPLE]

Runs the given `x2` over start-up workloads (`--version`, empty and printing Python, JavaScript
and TypeScript scripts), then over the JIT workloads `workloads/compile.py` (one small integer
loop: a typical first compile), `workloads/jit.py` and their JavaScript twins (a process's first
hot loops: root and side traces recorded, optimized, assembled and
installed, functions compiled by the baseline tier), each a fresh process under `trace.c`, which
records every address at which execution enters a code page, and maps the addresses to the
functions containing them (`nm`). A workload's compilation set is what it enters that the same
workload with `--jit=off --baseline=off` does not: the recorder, optimizer, assembler, baseline
compiler, installers and what compiled code calls. With P and J the Python and JavaScript
start-up sets, PC and JC the compilation sets of each language's JIT workloads and A and B those
of `compile.py` and `compile.js` alone (each language's first compile), the list is a sequence of
blocks, each in first-entry order, arranged so that P, J, A, B and JC each are one contiguous
range:

1. P;
2. J without P, PC and JC;
3. J ∩ PC without P (the members of A last);
4. A without JC;
5. A ∩ JC without B;
6. A ∩ B;
7. B without A;
8. the rest of JC;
9. the rest of PC;
10. the rest of what the JIT workloads enter.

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

PYTHON_STARTUP = [
    ("--version",),
    ("-S", "empty.py"),
    ("empty.py",),
    ("hello.py",),
]
JS_STARTUP = [
    ("empty.js",),
    ("hello.js",),
    ("hello.ts",),
]
PYTHON_JIT = [
    (str(HERE / "workloads/compile.py"),),
    (str(HERE / "workloads/jit.py"),),
]
JS_JIT = [
    (str(HERE / "workloads/compile.js"),),
    (str(HERE / "workloads/jit.js"),),
]
# What a JIT workload runs without compiling anything.
WITHOUT_JIT = ("--jit=off", "--baseline=off")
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


def trace(x2, library, work, runs):
    """Entry addresses of each of `runs` (argument tuples), in order, first occurrence only."""
    variable = "DYLD_INSERT_LIBRARIES" if sys.platform == "darwin" else "LD_PRELOAD"
    for name, text in SOURCES.items():
        (work / name).write_text(text)
    traces = []
    for arguments in runs:
        out = work / f"trace-{len(traces)}.txt"
        env = {k: v for k, v in os.environ.items() if not k.startswith(("PYTHON", "X2_"))}
        env.update({variable: str(library), "X2_TRACE_OUT": str(out)})
        result = subprocess.run([str(x2), *arguments], cwd=work, env=env, timeout=600,
                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        if result.returncode != 0:
            sys.exit(f"generate.py: `x2 {' '.join(arguments)}` under the tracer exited "
                     f"{result.returncode}:\n{result.stderr}")
        seen, ordered = set(), []
        for line in out.read_text().split():
            address = int(line, 16)
            if address not in seen:
                seen.add(address)
                ordered.append(address)
        traces.append(ordered)
    return traces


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

    groups = [PYTHON_STARTUP, JS_STARTUP, PYTHON_JIT, JS_JIT,
              [WITHOUT_JIT + run for run in PYTHON_JIT], [WITHOUT_JIT + run for run in JS_JIT]]
    with tempfile.TemporaryDirectory(prefix="x2-startup-order-") as directory:
        work = Path(directory)
        traces = trace(x2, build_tracer(work), work, [run for group in groups for run in group])
    traced_groups = []
    for group in groups:
        traced_groups.append(traces[: len(group)])
        traces = traces[len(group) :]
    python_startup, js_startup, python_jit, js_jit, python_off, js_off = traced_groups
    touched = {address // page for runs in traced_groups[:4] for run in runs for address in run}

    def functions(runs):
        names = (owner(address) for run in runs for address in run)
        return list(dict.fromkeys(name for name in names if name))

    python_startup = functions(python_startup)
    js_startup = functions(js_startup)

    def compilation(on, off):
        """What each run of `on` enters that the matching run of `off` does not, in order."""
        compiles = []
        for run, reference in zip(on, off):
            interpreted = set(functions([reference]))
            compiles.append([name for name in functions([run]) if name not in interpreted])
        return compiles

    python_compiles = compilation(python_jit, python_off)
    js_compiles = compilation(js_jit, js_off)
    python_compile = list(dict.fromkeys(name for run in python_compiles for name in run))
    js_compile = list(dict.fromkeys(name for run in js_compiles for name in run))
    first_python, first_js = python_compiles[0], js_compiles[0]
    pc, jc, a, b = set(python_compile), set(js_compile), set(first_python), set(first_js)
    p = set(python_startup)
    js_additions = [name for name in js_startup if name not in p]
    in_any_compile = pc | jc
    order = list(dict.fromkeys([
        *python_startup,
        *(name for name in js_additions if name not in in_any_compile),
        *(name for name in js_additions if name in pc and name not in a),
        *(name for name in js_additions if name in a),
        *(name for name in first_python if name not in jc),
        *(name for name in first_python if name in jc and name not in b),
        *(name for name in first_python if name in b),
        *first_js,
        *js_compile,
        *python_compile,
        *functions(python_jit),
        *functions(js_jit),
    ]))
    chosen = set(order)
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
    print(f"{destination.relative_to(ROOT)}: {len(order)} functions ({traced} traced: "
          f"{len(python_startup) + len(js_additions)} start-up, {len(in_any_compile)} "
          f"compilation; {len(order) - traced} kept), {len(touched)} code pages touched")


if __name__ == "__main__":
    main()
