"""Import every top-level module of the pinned stdlib in x2 and report which imports fail.

Usage: import_probe.py [--x2 PATH] [--jobs N] [--timeout S] [--list] [--xfail FILE]

Modules: every top-level ``.py`` module and package under ``sysconfig.get_path('stdlib')``,
every extension in its ``lib-dynload`` and every name in ``sys.builtin_module_names``, minus
``test``, ``antigravity`` (it opens a web browser), ``_testinternalcapi`` (CPython's tests of its
own internals: interpreter frames, code objects, the specializing interpreter, its JIT and
allocator, which x2 does not have), and kept only when the oracle itself imports the module
without error on this platform. The Tk family (``_tkinter``, ``tkinter``, ``idlelib``,
``turtledemo``) is probed exactly when the oracle imports ``_tkinter`` on this machine (Tcl/Tk
installed); otherwise all four are left out, since ``idlelib`` and ``turtledemo`` import without
Tk. Each module is imported in its own isolated (``-I``) x2 process from an empty
directory, so one crash or hang costs one module.

Output: one ``fail <module>: <exception line>`` line per failure, then ``import-probe: N ok,
M fail``. Modules named in ``corpus/import_probe.xfail`` (one per line, ``#`` comments) are
expected failures: the exit status is 1 when any other module fails, else 0. ``--list`` prints
the module list and exits.
"""

import argparse
import os
import subprocess
import sys
import sysconfig
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import oracle

EXCLUDED = {"test", "antigravity", "_testinternalcapi"}
# Probed only where the oracle imports `_tkinter` (see the module docstring).
TK_FAMILY = {"_tkinter", "tkinter", "idlelib", "turtledemo"}
XFAIL = oracle.CORPUS / "import_probe.xfail"


def candidates() -> list[str]:
    """Top-level module names of the pinned stdlib, before the oracle import check."""
    stdlib = Path(sysconfig.get_path("stdlib"))
    names = set(sys.builtin_module_names)
    for entry in stdlib.iterdir():
        if entry.name in {"site-packages", "__pycache__"} or entry.name.startswith("."):
            continue
        if entry.is_dir() and (entry / "__init__.py").is_file() and entry.name.isidentifier():
            names.add(entry.name)
        elif entry.suffix == ".py" and entry.stem.isidentifier():
            names.add(entry.stem)
    dynload = stdlib / "lib-dynload"
    if dynload.is_dir():
        for entry in dynload.iterdir():
            stem = entry.name.split(".", 1)[0]
            if entry.name.endswith(".so") and stem.isidentifier():
                names.add(stem)
    return sorted(name for name in names - EXCLUDED if not name.startswith("__"))


def attempt(cmd: list[str], module: str, cwd: str, timeout: float) -> str | None:
    """Import ``module`` with ``cmd``; ``None`` on success, else the failure's one-line description."""
    try:
        done = subprocess.run([*cmd, "-I", "-c", f"import {module}"], cwd=cwd,
                              env=oracle.child_env(), stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=timeout, check=False)
    except subprocess.TimeoutExpired:
        return f"timed out after {timeout:g} s"
    if done.returncode == 0:
        return None
    lines = [line for line in done.stderr.decode("utf-8", "replace").splitlines() if line.strip()]
    last = lines[-1].strip() if lines else ""
    return last or f"exit status {done.returncode}"


def probe(cmd: list[str], modules: list[str], jobs: int, timeout: float) -> dict[str, str]:
    """Failures of importing each of ``modules`` with ``cmd``: module → description."""
    with tempfile.TemporaryDirectory() as cwd, ThreadPoolExecutor(jobs) as pool:
        results = pool.map(lambda module: attempt(cmd, module, cwd, timeout), modules)
        return {module: failure for module, failure in zip(modules, results, strict=True)
                if failure is not None}


def expected(path: Path) -> set[str]:
    """Module names listed in the xfail file (missing file: none)."""
    if not path.is_file():
        return set()
    names = set()
    for line in path.read_text(encoding="utf-8").splitlines():
        name = line.split("#", 1)[0].strip()
        if name:
            names.add(name)
    return names


def main() -> int:
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Import every stdlib module in x2.")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    parser.add_argument("--timeout", type=float, default=30.0, help="seconds per module (default 30)")
    parser.add_argument("--list", action="store_true", help="print the module list and exit")
    parser.add_argument("--xfail", type=Path, default=XFAIL)
    args = parser.parse_args()
    names = candidates()
    unimportable = probe([sys.executable], names, args.jobs, args.timeout)
    tk = "_tkinter" in names and "_tkinter" not in unimportable
    modules = [name for name in names
               if name not in unimportable and (tk or name not in TK_FAMILY)]
    if args.list:
        print("\n".join(modules))
        return 0
    x2 = Path(args.x2)
    if not x2.is_absolute():
        x2 = oracle.ROOT / x2
    if not x2.is_file():
        oracle.die(f"no x2 binary at {x2}")
    failures = probe([str(x2)], modules, args.jobs, args.timeout)
    xfail = expected(args.xfail)
    unexpected = 0
    for module, failure in failures.items():
        mark = "xfail" if module in xfail else "fail"
        unexpected += module not in xfail
        print(f"{mark} {module}: {failure}")
    for module in sorted(xfail - set(failures)):
        print(f"xpass {module}")
    print(f"import-probe: {len(modules) - len(failures)} ok, {len(failures)} fail "
          f"({unexpected} unexpected) of {len(modules)} modules")
    return 1 if unexpected else 0


if __name__ == "__main__":
    sys.exit(main())
