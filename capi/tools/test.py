"""Build the C test extensions of capi/tests twice and compare their output under x2 and CPython.

Every capi/tests/<name>.c is a module <name> (PyInit_<name>, or PyModExport_<name>).  It is
compiled with the system C compiler

  - against capi/include, to target/capi-tests/x2/<name><x2 EXT_SUFFIX>, and
  - against the oracle's own headers, to target/capi-tests/cpython/<name><CPython EXT_SUFFIX>,

then capi/tests/run_<name>.py (one script per test; a script may import several test modules,
named in its `# modules:` header line) runs under x2 and under the oracle with the build
directory as argv[1]; stdout, stderr's last exception line and the exit status must be
identical.  Run this tool with the oracle (`cargo x capi-test` does).

Cython tests live in capi/tests/cython/: <name>.pyx plus run_<name>.py.  The host Cython
(--cython, $CYTHON, `cython` on PATH, or the running interpreter's Cython module) translates each
.pyx once; the C file is compiled against capi/include (where pyconfig.h selects Cython's
limited-API paths) and against the oracle's headers with -DCYTHON_LIMITED_API=1
-DCYTHON_USE_FREELISTS=0, so both interpreters run the same generated code.  Without Cython these
tests are skipped and reported as such; their results are reported on a separate line.

Stable-ABI tests live in capi/tests/abi3/: <name>.c (which defines Py_LIMITED_API itself) plus
run_<name>.py.  Each module is compiled once, against the oracle's own headers, to
target/capi-tests/abi3/<name>.abi3.so (<name>.abi3t.so when it defines Py_TARGET_ABI3T), and both
interpreters load that same binary (ADRs 0078, 0123).
A script whose header lines include `# x2-only: <reason>` checks behaviour CPython does not
share: it runs under x2 only and must exit with status 0 (skipped with --oracle-only).

Usage:
  test.py [NAME ...] [--x2 PATH] [--mode interp|baseline|jit|tiers|default] [--gc-stress]
          [--driver match|threaded] [--keep-going]
  test.py --oracle-only [NAME ...]   build against the oracle's headers and run under the oracle
                                     only (validates new tests without x2)
  test.py --build-only [NAME ...]    compile both variants, run nothing

--mode names x2's execution tiers as in corpus/tools/run.py: interp (the default:
--jit=off --baseline=off), baseline, jit, tiers, or default (x2's own defaults, both on).
"""

import argparse
import difflib
import os
import re
import shlex
import shutil
import subprocess
import sys
import sysconfig
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "corpus" / "tools"))
from run import MODES  # noqa: E402  (the tier flags of each execution mode)

TESTS = ROOT / "capi" / "tests"
INCLUDE = ROOT / "capi" / "include"
OUT = ROOT / "target" / "capi-tests"
CC = os.environ.get("CC", "cc")
# -Wno-format-zero-length: the format tests pass "" on purpose (GCC warns, clang does not).
WARNINGS = ["-Wall", "-Wextra", "-Wno-unused-parameter", "-Wno-missing-field-initializers",
            "-Wno-format-zero-length", "-Werror"]


def multiarch():
    """x2's sys.implementation._multiarch for this host."""
    if sys.platform == "darwin":
        return "darwin"
    machine = os.uname().machine
    return {"x86_64": "x86_64-linux-gnu", "aarch64": "aarch64-linux-gnu"}.get(machine, machine)


X2_SUFFIX = f".x2-315-{multiarch()}.so"


def link_flags():
    if sys.platform == "darwin":
        return ["-bundle", "-undefined", "dynamic_lookup"]
    return ["-shared"]


def compile_module(source, include, suffix, outdir, *, objects=()):
    outdir.mkdir(parents=True, exist_ok=True)
    target = outdir / (source.stem + suffix)
    target.unlink(missing_ok=True)
    cmd = [CC, "-std=c11", "-O1", "-g", "-fPIC", *WARNINGS, "-I", str(include), str(source),
           *map(str, objects), "-o", str(target), *link_flags()]
    done = subprocess.run(cmd, capture_output=True, text=True)
    if done.returncode != 0:
        return None, f"{shlex.join(cmd)}\n{done.stdout}{done.stderr}"
    return target, None


def compile_stock_probe(source, include, outdir):
    """Compiles the pristine-header test object for the two normal module links."""
    target = outdir / (source.stem + ".o")
    cmd = [CC, "-std=c11", "-O1", "-g", "-fPIC", *WARNINGS, "-I", str(include),
           "-c", str(source), "-o", str(target)]
    done = subprocess.run(cmd, capture_output=True, text=True)
    if done.returncode != 0:
        return None, f"{shlex.join(cmd)}\n{done.stdout}{done.stderr}"
    return target, None


def x2_only(script):
    """True when a run script's header marks it `# x2-only: <reason>`."""
    return any(re.match(r"#\s*x2-only:", line)
               for line in script.read_text(encoding="utf-8").splitlines()[:5])


def modules_of(script):
    """Test modules a run script imports: its stem, plus a `# modules: a, b` header."""
    names = [script.stem[len("run_"):]]
    for line in script.read_text(encoding="utf-8").splitlines()[:5]:
        match = re.match(r"#\s*modules:\s*(.+)", line)
        if match:
            names = [name.strip() for name in match.group(1).split(",") if name.strip()]
    return names


def run(cmd, build_dir, script, timeout):
    env = {key: value for key, value in os.environ.items() if not key.startswith("PYTHON")}
    env.update(PYTHONHASHSEED="0", PYTHONUTF8="1", PYTHONDONTWRITEBYTECODE="1")
    try:
        done = subprocess.run([*cmd, str(script), str(build_dir)], capture_output=True,
                              cwd=ROOT, env=env, timeout=timeout)
    except subprocess.TimeoutExpired:
        return None, "timeout", b""
    lines = [line for line in done.stderr.decode(errors="replace").splitlines()
             if line and not line.startswith(" ")]
    last = lines[-1] if lines else "(no message)"
    return done.returncode, last if done.returncode else "", done.stdout


def describe(result):
    status, last, _ = result
    return f"exit {status}" + (f", {last}" if last else "")


ABI3_TESTS = TESTS / "abi3"
ABI3_SUFFIX = ".abi3.so"
ABI3T_SUFFIX = ".abi3t.so"

CYTHON_TESTS = TESTS / "cython"
CYTHON_DEFINES = ["-DCYTHON_LIMITED_API=1", "-DCYTHON_USE_FREELISTS=0"]


def find_cython(explicit):
    """The command that runs the host Cython, or None."""
    if explicit:
        return [explicit]
    if os.environ.get("CYTHON"):
        return shlex.split(os.environ["CYTHON"])
    found = shutil.which("cython")
    if found:
        return [found]
    try:
        import Cython  # noqa: F401
    except ImportError:
        return None
    return [sys.executable, "-m", "cython"]


def cythonize(cython, source, outdir):
    """Translates `source` (.pyx) to C in `outdir`; (path, error)."""
    outdir.mkdir(parents=True, exist_ok=True)
    target = outdir / (source.stem + ".c")
    target.unlink(missing_ok=True)
    cmd = [*cython, "-3", str(source), "-o", str(target)]
    done = subprocess.run(cmd, capture_output=True, text=True)
    if done.returncode != 0:
        return None, f"{shlex.join(cmd)}\n{done.stdout}{done.stderr}"
    return target, None


def compile_cython(source, include, suffix, outdir, defines):
    """Compiles Cython's generated C (its warnings are not ours: -w)."""
    outdir.mkdir(parents=True, exist_ok=True)
    target = outdir / (source.stem + suffix)
    target.unlink(missing_ok=True)
    cmd = [CC, "-O1", "-g", "-fPIC", "-w", *defines, "-I", str(include), str(source), "-o",
           str(target), *link_flags()]
    done = subprocess.run(cmd, capture_output=True, text=True)
    if done.returncode != 0:
        return None, f"{shlex.join(cmd)}\n{done.stdout}{done.stderr}"
    return target, None


def main():
    parser = argparse.ArgumentParser(description="C API test extensions: x2 against CPython.")
    parser.add_argument("names", nargs="*", help="run scripts by test name (default: all)")
    parser.add_argument("--x2", default=str(ROOT / "target" / "release" / "x2"))
    parser.add_argument("--mode", choices=tuple(MODES), default="interp",
                        help="x2's execution tiers (default interp: --jit=off --baseline=off)")
    parser.add_argument("--gc-stress", action="store_true", help="run x2 with --gc-stress")
    parser.add_argument("--gc-verify", action="store_true", help="run x2 with --gc-verify")
    parser.add_argument("--driver", choices=("match", "threaded"))
    parser.add_argument("--oracle-only", action="store_true")
    parser.add_argument("--build-only", action="store_true")
    parser.add_argument("--keep-going", action="store_true")
    parser.add_argument("--timeout", type=float, default=120.0)
    parser.add_argument("--cython", help="the Cython command (default: $CYTHON, PATH, import)")
    parser.add_argument("--no-cython", action="store_true", help="skip the Cython tests")
    parser.add_argument("--require-cython", action="store_true",
                        help="fail instead of skipping when Cython is not available")
    args = parser.parse_args()

    c_scripts = sorted(TESTS.glob("run_*.py"))
    cy_scripts = [] if args.no_cython else sorted(CYTHON_TESTS.glob("run_*.py"))
    abi3_scripts = sorted(ABI3_TESTS.glob("run_*.py"))
    if args.names:
        wanted = set(args.names)
        c_scripts = [s for s in c_scripts if s.stem[len("run_"):] in wanted]
        cy_scripts = [s for s in cy_scripts if s.stem[len("run_"):] in wanted]
        abi3_scripts = [s for s in abi3_scripts if s.stem[len("run_"):] in wanted]
        found = {s.stem[len("run_"):] for s in c_scripts + cy_scripts + abi3_scripts}
        missing = wanted - found
        if missing:
            print("capi-test: no run script for " + ", ".join(sorted(missing)), file=sys.stderr)
            return 2
    cython = find_cython(args.cython) if cy_scripts else None
    skipped_cython = 0
    if cy_scripts and cython is None and args.require_cython:
        print("capi-test: Cython not available (--require-cython)", file=sys.stderr)
        return 1
    if cy_scripts and cython is None:
        skipped_cython = len(cy_scripts)
        print(f"capi-test: Cython not available, {skipped_cython} Cython tests skipped")
        cy_scripts = []
    if not c_scripts and not cy_scripts and not abi3_scripts:
        print("capi-test: no tests selected", file=sys.stderr)
        return 2 if not skipped_cython else 0

    cpython_include = Path(sysconfig.get_path("include"))
    cpython_suffix = sysconfig.get_config_var("EXT_SUFFIX")
    x2_dir, cpython_dir = OUT / "x2", OUT / "cpython"
    cy_x2_dir, cy_cpython_dir, cy_c_dir = OUT / "cython-x2", OUT / "cython-cpython", OUT / "cython-c"
    abi3_dir = OUT / "abi3"
    # Each module is rebuilt in place (the compiler replaces its file); directories are never
    # wiped, so a concurrent run of other tests keeps its modules.
    failures = []
    sources = sorted({name for script in c_scripts for name in modules_of(script)})
    with tempfile.TemporaryDirectory(prefix="x2-capi-tests-") as temp:
        for name in sources:
            source = TESTS / f"{name}.c"
            if not source.is_file():
                failures.append(f"{name}: missing {source.relative_to(ROOT)}")
                continue
            objects = ()
            if name == "t_numbers":
                obj, error = compile_stock_probe(TESTS / "t_numbers_stock.c", cpython_include,
                                                 Path(temp))
                if error:
                    failures.append(f"{name}: pristine-header probe failed\n{error}")
                    continue
                objects = (obj,)
            _, error = compile_module(source, cpython_include, cpython_suffix, cpython_dir,
                                      objects=objects)
            if error:
                failures.append(f"{name}: build against CPython headers failed\n{error}")
            if not args.oracle_only:
                _, error = compile_module(source, INCLUDE, X2_SUFFIX, x2_dir, objects=objects)
                if error:
                    failures.append(f"{name}: build against capi/include failed\n{error}")
    cy_sources = sorted({name for script in cy_scripts for name in modules_of(script)})
    for name in cy_sources:
        pyx = CYTHON_TESTS / f"{name}.pyx"
        if not pyx.is_file():
            failures.append(f"{name}: missing {pyx.relative_to(ROOT)}")
            continue
        generated, error = cythonize(cython, pyx, cy_c_dir)
        if error:
            failures.append(f"{name}: cython failed\n{error}")
            continue
        _, error = compile_cython(generated, cpython_include, cpython_suffix, cy_cpython_dir,
                                  CYTHON_DEFINES)
        if error:
            failures.append(f"{name}: build against CPython headers failed\n{error}")
        if not args.oracle_only:
            _, error = compile_cython(generated, INCLUDE, X2_SUFFIX, cy_x2_dir, [])
            if error:
                failures.append(f"{name}: build against capi/include failed\n{error}")
    abi3_sources = sorted({name for script in abi3_scripts for name in modules_of(script)})
    for name in abi3_sources:
        source = ABI3_TESTS / f"{name}.c"
        if not source.is_file():
            failures.append(f"{name}: missing {source.relative_to(ROOT)}")
            continue
        suffix = ABI3T_SUFFIX if "Py_TARGET_ABI3T" in source.read_text() else ABI3_SUFFIX
        _, error = compile_module(source, cpython_include, suffix, abi3_dir)
        if error:
            failures.append(f"{name}: build against CPython headers failed\n{error}")
    built = len(sources) + len(cy_sources) + len(abi3_sources)
    if failures or args.build_only:
        for failure in failures:
            print(f"FAIL {failure}")
        print(f"capi-test: built {built} modules, {len(failures)} build failures")
        return 1 if failures else 0

    x2_cmd = [args.x2, *MODES[args.mode]]
    if args.driver:
        x2_cmd.append(f"--driver={args.driver}")
    if args.gc_stress:
        x2_cmd.append("--gc-stress")
    if args.gc_verify:
        x2_cmd.append("--gc-verify")
    groups = [("capi-test", c_scripts, x2_dir, cpython_dir),
              ("capi-test (cython)", cy_scripts, cy_x2_dir, cy_cpython_dir),
              ("capi-test (abi3)", abi3_scripts, abi3_dir, abi3_dir)]
    summaries, stop = [], False
    for label, scripts, x2_build, cpython_build in groups:
        if not scripts:
            continue
        passed = 0
        for script in scripts:
            if stop:
                break
            name = script.stem[len("run_"):]
            if x2_only(script):
                if args.oracle_only:
                    print(f"--- {name}: x2 only, skipped")
                    passed += 1
                    continue
                actual = run(x2_cmd, x2_build, script, args.timeout)
                if actual[0] == 0:
                    passed += 1
                    print(f"pass {name} (x2 only)")
                    continue
                failures.append(name)
                print(f"FAIL {name}: x2 {describe(actual)} (x2 only, exit 0 expected)")
                for line in actual[2].decode(errors="replace").splitlines()[:40]:
                    print("    " + line)
                if not args.keep_going:
                    stop = True
                continue
            expected = run([sys.executable], cpython_build, script, args.timeout)
            if args.oracle_only:
                sys.stdout.buffer.write(expected[2])
                print(f"--- {name}: {describe(expected)}")
                if expected[0] != 0:
                    failures.append(name)
                else:
                    passed += 1
                continue
            actual = run(x2_cmd, x2_build, script, args.timeout)
            if actual == expected:
                passed += 1
                print(f"pass {name}")
                continue
            failures.append(name)
            print(f"FAIL {name}: x2 {describe(actual)}, cpython {describe(expected)}")
            diff = difflib.unified_diff(expected[2].decode(errors="replace").splitlines(),
                                        actual[2].decode(errors="replace").splitlines(),
                                        "cpython", "x2", lineterm="", n=2)
            for line in list(diff)[:40]:
                print("    " + line)
            if not args.keep_going:
                stop = True
        summaries.append(f"{label}: {passed}/{len(scripts)} passed")
    if skipped_cython:
        summaries.append(f"capi-test (cython): skipped ({skipped_cython} tests, no Cython)")
    for summary in summaries:
        print(summary)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
