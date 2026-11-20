"""Per-operation cost of the C API: x2 (``off``: the interpreter, ``on``: the JIT) against CPython.

``off`` runs ``x2 --jit=off --baseline=off``, ``on`` runs ``x2 --jit=on --baseline=off``.

Builds capi/bench/capibench.c twice (against capi/include and against the oracle's headers, as
capi/tools/test.py does), then times every case in a fresh process per implementation:

  - nanoseconds per operation: best of --repeats timed loops of --n operations in the process,
    after one warm-up loop (the JIT compiles there);
  - instructions per operation on Linux: `perf stat -e instructions:u` of two runs with --n and
    2 × --n operations, so start-up and module import cancel out.

Python-side cases run `for _ in range(n): STMT`, so their numbers include the loop (case
`loop`, to subtract) and the call into C; `c_*` cases run a loop inside C and measure one C API
call per iteration.

`np_*` cases (numpy-shaped loops) run when both --numpy-site (x2's PYTHONPATH holding numpy)
and --numpy-python (an oracle with numpy installed) are given.

Usage (run with the oracle):
  capibench.py [--x2 PATH] [--n N] [--repeats R] [--no-insn] [--impls oracle,off,on]
               [--numpy-site DIR --numpy-python PATH] [CASE ...]
"""

import argparse
import importlib.util
import os
import re
import subprocess
import sys
import sysconfig
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "capi" / "bench" / "capibench.c"
OUT = ROOT / "target" / "capibench"

# name: (setup, statement); `n` is the operation count, `m` the module.
CASES = {
    "loop": ("", "pass"),
    "py_call": ("def f(): pass", "f()"),
    "py_call_one": ("def f(x): return x", "f(1)"),
    "noargs": ("f = m.noargs", "f()"),
    "meth_o": ("f = m.one", "f(1)"),
    "fastcall": ("f = m.fast", "f(1)"),
    "fastcall_kw": ("f = m.fastkw", "f(1)"),
    "varargs": ("f = m.varargs", "f(1)"),
    "method": ("o = m.Plain()", "o.method()"),
    "method_default": ("o = m.Generic()", "o.method()"),
    "slot_add": ("o = m.Generic()", "o + o"),
    "slot_neg": ("o = m.Generic()", "-o"),
    "slot_eq": ("o = m.Generic()", "o == o"),
    "member_get": ("o = m.Gc()", "o.member"),
    "member_set": ("o = m.Gc()", "o.member = 5"),
    "getset_get": ("o = m.Gc()", "o.prop"),
    "getset_set": ("o = m.Gc()", "o.prop = 5"),
    "getattro": ("o = m.Plain()", "o.dyn"),
    "new_plain": ("C = m.Plain", "C()"),
    "new_gc": ("C = m.Gc", "C()"),
    "c_call_py": ("def f(): pass", None),
    "c_call_py_one": ("def f(x): return x", None),
    "c_call_builtin": ("", None),
    "c_incref": ("o = [1]", None),
    "c_as_long": ("", None),
    "c_from_long": ("", None),
    "c_as_double": ("", None),
    "c_as_utf8": ("s = 'hello world'", None),
    "c_list_get": ("l = list(range(64))", None),
    "c_tuple_get": ("t = tuple(range(64))", None),
    "c_dict_get": ("d = {str(i): i for i in range(64)}; k = '17'", None),
    "c_buffer": ("b = b'x' * 100", None),
    "c_getattr": ("o = m.Gc(); name = 'member'", None),
    "np_getitem": ("import numpy as np; a = np.arange(100.0)", "a[5]"),
    "np_setitem": ("import numpy as np; a = np.arange(100.0)", "a[5] = 1.5"),
    "np_add_small": ("import numpy as np; b = np.arange(4.0)", "b + b"),
    "np_ufunc_1": ("import numpy as np; c = np.ones(1); add = np.add", "add(c, c)"),
    "np_scalar_mul": ("import numpy as np; x = np.float64(1.5)", "x * x"),
    "np_sum_small": ("import numpy as np; b = np.arange(4.0)", "b.sum()"),
    "np_len_shape": ("import numpy as np; a = np.arange(100.0)", "a.shape"),
}

# The statement of each C-side loop, run once with the count `n`.
C_LOOPS = {
    "c_call_py": "m.loop_call(f, n)",
    "c_call_py_one": "m.loop_call_one(f, 1, n)",
    "c_call_builtin": "m.loop_call_one(abs, -1, n)",
    "c_incref": "m.loop_incref(o, n)",
    "c_as_long": "m.loop_as_long(12345, n)",
    "c_from_long": "m.loop_from_long(n)",
    "c_as_double": "m.loop_as_double(1.5, n)",
    "c_as_utf8": "m.loop_as_utf8(s, n)",
    "c_list_get": "m.loop_list_get(l, n)",
    "c_tuple_get": "m.loop_tuple_get(t, n)",
    "c_dict_get": "m.loop_dict_get(d, k, n)",
    "c_buffer": "m.loop_buffer(b, n)",
    "c_getattr": "m.loop_getattr(o, name, n)",
}


def child(build, case, n, repeats):
    """Runs one case in this process and prints the best nanoseconds per operation."""
    sys.path.insert(0, build)
    import capibench as m

    setup, stmt = CASES[case]
    if stmt is None:
        body = f"    {C_LOOPS[case]}\n"
    else:
        body = f"    for _ in range(n):\n        {stmt}\n"
    namespace = {"m": m}
    exec(setup, namespace)
    exec(f"def run(n):\n{body}", namespace)
    run = namespace["run"]
    run(n)
    best = None
    for _ in range(repeats):
        start = time.perf_counter_ns()
        run(n)
        elapsed = time.perf_counter_ns() - start
        best = elapsed if best is None else min(best, elapsed)
    print(f"{best / n:.2f}")


def load_test_tool():
    """capi/tools/test.py as a module (its compile helpers and suffixes)."""
    spec = importlib.util.spec_from_file_location("capi_test_tool", ROOT / "capi/tools/test.py")
    tool = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(tool)
    return tool


def build():
    """Compiles the module for x2 and for the oracle; returns both build directories."""
    tool = load_test_tool()
    x2_dir, cpython_dir = OUT / "x2", OUT / "cpython"
    cpython_include = sysconfig.get_paths()["include"]
    for include, suffix, outdir in ((tool.INCLUDE, tool.X2_SUFFIX, x2_dir),
                                    (cpython_include, sysconfig.get_config_var("EXT_SUFFIX"),
                                     cpython_dir)):
        _, error = tool.compile_module(SOURCE, include, suffix, outdir)
        if error:
            sys.exit(f"capibench: build failed\n{error}")
    return x2_dir, cpython_dir


def run_child(cmd, build_dir, case, n, repeats, insn, path=None):
    """(ns per op, instructions of the whole process or None) of one child run; `path` is
    the child's PYTHONPATH."""
    argv = [*cmd, str(Path(__file__)), "--child", str(build_dir), case, str(n), str(repeats)]
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("PYTHON", "X2_"))}
    env.update(PYTHONHASHSEED="0")
    if path:
        env["PYTHONPATH"] = path
    # `perf stat` counts every thread: BLAS worker threads must not spin beside the loop.
    env.update(OPENBLAS_NUM_THREADS="1", OMP_NUM_THREADS="1")
    count = None
    if insn:
        with tempfile.NamedTemporaryFile("r", suffix=".perf") as stat:
            done = subprocess.run(["perf", "stat", "-x,", "-e", "instructions:u", "-o",
                                   stat.name, *argv], capture_output=True, text=True, env=env,
                                  timeout=300)
            found = re.search(r"^(\d+),[^\n]*instructions", stat.read(), re.M)
            count = int(found.group(1)) if found else None
    else:
        done = subprocess.run(argv, capture_output=True, text=True, env=env, timeout=300)
    if done.returncode != 0:
        tail = (done.stderr.strip().splitlines() or ["?"])[-1]
        return None, tail
    return float(done.stdout.split()[-1]), count


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--x2", default=str(ROOT / "target/release/x2"))
    parser.add_argument("--n", type=int, default=200_000)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--impls", default="oracle,off,on")
    parser.add_argument("--no-insn", action="store_true")
    parser.add_argument("--numpy-site", help="PYTHONPATH with numpy for x2 (np_* cases)")
    parser.add_argument("--numpy-python", help="the oracle with numpy installed (np_* cases)")
    parser.add_argument("--child", nargs=4, metavar=("BUILD", "CASE", "N", "REPEATS"))
    parser.add_argument("cases", nargs="*")
    args = parser.parse_args()
    if args.child:
        build_dir, case, n, repeats = args.child
        child(build_dir, case, int(n), int(repeats))
        return 0
    x2_dir, cpython_dir = build()
    impls = {
        "oracle": ([sys.executable], cpython_dir),
        "off": ([args.x2, "--jit=off", "--baseline=off"], x2_dir),
        "on": ([args.x2, "--jit=on", "--baseline=off"], x2_dir),
    }
    chosen = [name for name in args.impls.split(",") if name]
    insn = not args.no_insn and sys.platform == "linux"
    header = "case".ljust(16) + "".join(f"{name + ' ns':>12}" for name in chosen)
    if insn:
        header += "".join(f"{name + ' insn':>12}" for name in chosen)
    print(header, flush=True)
    numpy = bool(args.numpy_site and args.numpy_python)
    cases = args.cases or [case for case in CASES if numpy or not case.startswith("np_")]
    for case in cases:
        times, counts = [], []
        for name in chosen:
            cmd, build_dir = impls[name]
            path = None
            if case.startswith("np_"):
                if name == "oracle":
                    cmd = [args.numpy_python]
                else:
                    path = args.numpy_site
            ns, count = run_child(cmd, build_dir, case, args.n, args.repeats, insn, path)
            if ns is None:
                times.append("FAIL")
                counts.append("")
                print(f"  {name} {case}: {count}", file=sys.stderr)
                continue
            times.append(f"{ns:.1f}")
            if insn:
                # Each count is the smaller of two runs: the first run of a process may
                # write caches (bytecode, numpy's) the second one reads.
                _, again = run_child(cmd, build_dir, case, args.n, args.repeats, insn, path)
                count = min(count, again) if count and again else None
                doubles = [run_child(cmd, build_dir, case, 2 * args.n, args.repeats, insn,
                                     path)[1] for _ in range(2)]
                double = min(doubles) if all(doubles) else None
                # The child runs 1 + repeats loops of n operations.
                loops = 1 + args.repeats
                per_op = (double - count) / (loops * args.n) if count and double else None
                counts.append("?" if per_op is None else f"{per_op:.0f}")
        line = case.ljust(16) + "".join(f"{value:>12}" for value in times)
        if insn:
            line += "".join(f"{value:>12}" for value in counts)
        print(line, flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
