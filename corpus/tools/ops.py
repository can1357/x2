"""Cost of one JavaScript operation: x2 in each tier against bun or node in the matching mode.

Usage: ops.py [OP ...] [--x2 PATH ...] [--js bun|node|none] [--tiers interp,baseline,jit,default]
              [--metric instructions|cpu] [--seconds S] [--repeat N]

Each OP (default: all of ``OPS``; a name selects every op it is a prefix of) is a loop of N1 and
of N2 iterations in a fresh process. (count(N2) - count(N1)) / (N2 - N1) is the cost of one
iteration, the loop's own increment and compare included; start-up and JIT compilation cancel.

``--metric=instructions`` (the default) counts instructions retired (``counters.py``: the whole
task's, kernel included, from ``proc_pid_rusage`` on macOS; user-mode ``instructions:u`` from
``perf_event_open`` on Linux). They barely depend on machine load, so builds compare on a busy
machine; each cell is the smaller of two measurements, since JIT and GC timing still move them by
a few instructions. Across implementations a count is a proxy: an instruction of one costs no
more than one of another only on average. Counts do not see how fast the instructions run (cache
misses, long dependency chains, divisions): ``--metric=cpu`` measures the process's user plus
system CPU time instead (``wait4``, microsecond resolution), in nanoseconds per iteration. A first pair at the
default sizes estimates every implementation's cost; N2 then grows until the difference costs
about ``--seconds`` (default 0.3) of CPU in the fastest implementation of the tier and at most
four times that in the slowest, and each cell is the median of ``--repeat`` (default 5) pairs.
CPU time moves with load and clock speed: compare builds measured in one run, on a quiet machine.

``--x2`` (repeatable; default ``target/release/x2``) adds a column per build, named by the
checkout holding it. The reference runtime runs each tier in its closest mode: ``interp`` without
its JIT (``BUN_JSC_useJIT=0``, ``node --jitless``), ``baseline`` with only its baseline compiler
(``BUN_JSC_useDFGJIT=0``: JavaScriptCore's LLInt and Baseline JIT; ``node --no-opt --no-maglev``:
Ignition and Sparkplug), ``jit`` and ``default`` with everything on. Every run's stdout must match
the reference's (the first build's when ``--js=none``); a cell shows ``WRONG`` otherwise and
``FAILED`` when the program fails.
"""
import argparse
import os
import re
import shutil
import statistics
import subprocess
import tempfile
from pathlib import Path

import counters

# Whether instructions can be counted here; CPU time is measured either way.
COUNTING = counters.unavailable() is None
N1, N2 = 200_000, 1_200_000
# The most iterations a CPU-time run sizes a loop to, and the least nanoseconds per iteration it
# assumes (a cycle at 4 GHz), so a near-free op does not size its loop past what runs in seconds.
N_MAX, FLOOR_NS = 1_000_000_000, 0.25
TIERS = {
    "interp": ["--jit=off", "--baseline=off"],
    "baseline": ["--jit=off", "--baseline=on"],
    "jit": ["--jit=on", "--baseline=off"],
    "default": [],
}
# Reference mode per tier: (environment, flags).
REFERENCE_MODES = {
    "bun": {"interp": ({"BUN_JSC_useJIT": "0"}, []), "baseline": ({"BUN_JSC_useDFGJIT": "0"}, [])},
    "node": {"interp": ({}, ["--jitless"]), "baseline": ({}, ["--no-opt", "--no-maglev"])},
}
GENERATOR = "function* g(n) {\n  for (let i = 0; i < n; i++) yield i;\n}\n"
# name: (setup, body, result). The body runs once per iteration with `i` the counter and `t` an
# accumulator; `result` is printed at the end so every implementation's output can be compared.
OPS = {
    "loop": ("", "", "0"),
    "call": ("function f(x) { return x + 1; }", "t = f(t);", "t"),
    "closure call": ("const k = 3; const f = (x) => x + k;", "t += f(i & 7);", "t"),
    "int arith": ("", "t = (t + (i % 7) * 3) | 0;", "t"),
    "float arith": ("let x = 0.5;", "x = x * 1.0000001 + 0.25;", "x"),
    "obj.prop": ("const o = { x: 1, y: 2 };", "t += o.y;", "t"),
    "obj.prop=": ("const o = { x: 1, y: 2 };", "o.y = i;", "o.y"),
    "new object": ("", "const o = { a: i, b: 2 }; t += o.a;", "t"),
    "new class": ("class P { constructor(x) { this.x = x; } }", "t += new P(i).x;", "t"),
    "arr.push+pop": ("const a = [1, 2, 3];", "t += a.push(i); t += a.pop();", "t"),
    "arr[i]": ("const a = [1, 2, 3, 4, 5, 6, 7, 8];", "t += a[i & 7];", "t"),
    "arr[i]=": ("const a = [1, 2, 3, 4, 5, 6, 7, 8];", "a[i & 7] = i;", "a[3]"),
    "arr.length": ("const a = [1, 2, 3];", "t += a.length;", "t"),
    "arr.includes": ("const a = [1, 2, 3, 4, 5, 6, 7, 8];", "if (a.includes(i & 15)) t++;", "t"),
    "arr.includes wide": ("const a = [1, 20, 300, 4000, 5, 60, 7, 8000];", "if (a.includes(i & 15)) t++;", "t"),
    "arr.includes f64": ("const a = [1.5, 2, 3, 4, 5, 6, 7, 8];", "if (a.includes(i & 15)) t++;", "t"),
    "arr.indexOf": ("const a = [1, 2, 3, 4, 5, 6, 7, 8];", "t += a.indexOf(i & 15);", "t"),
    "arr.shift+push": ("const a = [1, 2, 3, 4];", "a.push(i); t += a.shift();", "t"),
    "map.get": ("const m = new Map([[1, 2], [3, 4]]);", "t += m.get(1);", "t"),
    "map.set": ("const m = new Map([[1, 2], [3, 4]]);", "m.set(1, i);", "m.get(1)"),
    "map.has": ("const m = new Map([[1, 2], [3, 4]]);", "if (m.has(i & 3)) t++;", "t"),
    "map.delete+set": ("const m = new Map([[1, 2], [3, 4]]);", "m.delete(1); m.set(1, i);", "m.get(1)"),
    "set.add": ("const s = new Set([1, 2, 3]);", "s.add(i & 3);", "s.size"),
    "set.has": ("const s = new Set([1, 2, 3]);", "if (s.has(i & 3)) t++;", "t"),
    "str.charCodeAt": ('const s = "abcdefgh";', "t += s.charCodeAt(i & 7);", "t"),
    "str[i]": ('const s = "abcdefgh";', 'if (s[i & 7] === "c") t++;', "t"),
    "str.length": ('const s = "abcdefgh";', "t += s.length;", "t"),
    "str ===": ('const ks = ["alpha", "beta"];', 'if (ks[i & 1] === "beta") t++;', "t"),
    "str +": ("", 'const s = "ab" + i; t += s.length;', "t"),
    "str concat": ('const ks = ["alpha", "beta"];', "const s = ks[i & 1] + ks[(i >> 1) & 1]; t += s.length;", "t"),
    "String(i)": ("", "t += String(i).length;", "t"),
    "template": ("", "const s = `a${i}b`; t += s.length;", "t"),
    "float + str": ("", 'const s = i * 0.25 + "x"; t += s.length;', "t"),
    "obj[key]": ('const o = { alpha: 1, beta: 2, gamma: 3 }; const ks = ["alpha", "beta", "gamma"];',
                 "t += o[ks[i % 3]];", "t"),
    "obj[key]=": ('const o = { alpha: 1, beta: 2, gamma: 3 }; const ks = ["alpha", "beta", "gamma"];',
                  "o[ks[i % 3]] = i;", "o.beta"),
    "key in obj": ('const o = { alpha: 1, beta: 2, gamma: 3 }; const ks = ["alpha", "beta", "gamma"];',
                   "if (ks[i % 3] in o) t++;", "t"),
    "absent in obj": ('const o = { alpha: 1, beta: 2, gamma: 3 }; const ks = ["delta", "eps", "zeta"];',
                      "if (ks[i % 3] in o) t++;", "t"),
    "Math.floor": ("", "t += Math.floor(i * 0.5);", "t"),
    "Math.max": ("", "t += Math.max(i, 7);", "t"),
    "Math.sqrt": ("", "t += Math.sqrt(i);", "t"),
    "bigint +": ("let b = 0n;", "b += 3n;", "b"),
    "re alt match": ('const s = "acgtagggtaaacgtgtttaccctacgtac".repeat(8);',
                     "t += s.match(/agggtaaa|tttaccct/g).length;", "t"),
    "re alt replace": ('const s = ">x\\nacgtacgt\\nacgt\\n".repeat(4);',
                       't += s.replace(/>.*\\n|\\n/g, "").length;', "t"),
    "re test": ('const r = /ab+c|xyz/; const ks = ["xxabbbc", "xxxxxx"];', "if (r.test(ks[i & 1])) t++;", "t"),
    "JSON.stringify": ('const o = { a: 1, b: "x", c: [1, 2] };', "t += JSON.stringify(o).length;", "t"),
    "JSON.parse": ('const s = \'{"a":1,"b":"x","c":[1,2]}\';', "t += JSON.parse(s).a;", "t"),
    "gen for-of": (GENERATOR, None, "t"),
    "throw Error": ("", 'try { throw new Error("x"); } catch (e) { t += e.message.length; }', "t"),
    "throw subclass": ('class MyError extends Error { constructor(m) { super(m); this.name = "MyError"; } }',
                       'try { throw new MyError("x"); } catch (e) { t += e.message.length + e.name.length; }', "t"),
}


def source(op, n):
    """The program running `op` for `n` iterations inside `main()`."""
    setup, body, result = OPS[op]
    if body is None:
        return (f"{setup}function main() {{\n  let t = 0;\n  for (const v of g({n})) t += v;\n"
                f"  console.log(String({result}));\n}}\nmain();\n")
    return (f"function main() {{\n  let t = 0;\n  {setup}\n  for (let i = 0; i < {n}; i++) {{\n    {body}\n  }}\n"
            f"  console.log(String({result}));\n}}\nmain();\n")


def count(cmd, env, metric):
    """`cmd`'s cost in `metric` (instructions retired, or user plus system CPU nanoseconds) and
    its stdout, or (None, output) when it failed. Both come from one counted run; CPU time needs
    no counter, so without one it comes from a plain run."""
    popen = {"stdout": subprocess.PIPE, "stderr": subprocess.DEVNULL, "env": {**os.environ, **(env or {})},
             "text": True}
    if metric == "cpu" and not COUNTING:
        p = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, **popen)
        out = p.stdout.read()
        _, status, usage = os.wait4(p.pid, 0)
        p.returncode = os.waitstatus_to_exitcode(status)
        instructions = None
    else:
        p = counters.launch(cmd, **popen)
        out = p.stdout.read()
        reaped = counters.reap(p)
        usage, instructions = reaped.usage, reaped.instructions
    if p.returncode:
        return None, out
    return ((usage.ru_utime + usage.ru_stime) * 1e9 if metric == "cpu" else instructions), out


def label(path):
    """Column title of an x2 build: the checkout holding `target/<profile>/x2`, else the path."""
    parts = Path(path).resolve().parts
    return parts[-4] if len(parts) >= 4 and parts[-3] == "target" else path


def per_iteration(pairs, cmd, env, want, metric):
    """One iteration's cost in `metric` from each pair of (path, iterations) programs, or
    `WRONG`/`FAILED`; `want` maps iterations to the expected stdout (the first run's)."""
    values = []
    for pair in pairs:
        counts = []
        for path, n in pair:
            c, out = count([*cmd, path], env, metric)
            if c is None:
                return "FAILED"
            if want.setdefault(n, out) != out:
                return "WRONG"
            counts.append(c)
        values.append((counts[1] - counts[0]) / (pair[1][1] - pair[0][1]))
    return values


def sized(estimates, seconds):
    """N2 at which the difference costs about `seconds` of CPU in the fastest implementation
    (nanoseconds per iteration `estimates`) and at most four times that in the slowest."""
    fast, slow = max(min(estimates), FLOOR_NS), max(max(estimates), FLOOR_NS)
    n = min(int(seconds * 1e9 / fast), int(4 * seconds * 1e9 / slow), N_MAX)
    return N1 + max(n, N2 - N1)


def cell(values, metric):
    """The table cell of `per_iteration`'s result: the smallest count, or the median time."""
    if isinstance(values, str):
        return values
    if metric == "cpu":
        return f"{statistics.median(values):.1f}"
    return f"{min(values):.0f}"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("ops", nargs="*", help="op names or prefixes (default: all)")
    parser.add_argument("--x2", action="append", help="x2 build (repeatable; default target/release/x2)")
    parser.add_argument("--js", choices=("bun", "node", "none"), default="node", help="reference runtime")
    parser.add_argument("--tiers", default=",".join(TIERS), help="comma list of " + ", ".join(TIERS))
    parser.add_argument("--metric", choices=("instructions", "cpu"), default="instructions",
                        help="instructions retired, or user+system CPU nanoseconds per iteration")
    parser.add_argument("--seconds", type=float, default=0.3,
                        help="cpu: CPU seconds the fastest implementation spends in the measured difference")
    parser.add_argument("--repeat", type=int, default=5, help="cpu: pairs per cell (the median is shown)")
    args = parser.parse_args()
    if args.metric == "instructions" and (reason := counters.unavailable()):
        parser.error(f"{reason}; --metric=cpu measures CPU time instead")
    builds = args.x2 or ["target/release/x2"]
    tiers = args.tiers.split(",")
    if unknown := [t for t in tiers if t not in TIERS]:
        parser.error(f"unknown tier {unknown[0]!r}")
    ops = [op for op in OPS if not args.ops or any(op.startswith(name) for name in args.ops)]
    if not ops:
        parser.error("no op matches " + " ".join(args.ops))
    reference = None
    if args.js != "none":
        reference = shutil.which(args.js)
        if reference is None:
            parser.error(f"{args.js} is not on PATH (--js=none measures x2 alone)")
        version = subprocess.run([reference, "--version"], capture_output=True, text=True).stdout.strip()
    titles = [label(b) for b in builds] + ([f"{args.js} {version.lstrip('v')}"] if reference else [])
    unit = "user+system CPU ns" if args.metric == "cpu" else "instructions"
    print(f"{unit} per iteration\n")
    print("| op | tier | " + " | ".join(titles) + " |")
    print("|---|---|" + "---|" * len(titles), flush=True)
    with tempfile.TemporaryDirectory(prefix="ops-") as work:
        for op in ops:
            def program(n, op=op):
                path = os.path.join(work, f"{re.sub(r'[^a-z]', '_', op.lower())}_{n}.js")
                if not os.path.exists(path):
                    Path(path).write_text(source(op, n))
                return path, n
            base = (program(N1), program(N2))
            want = {}
            for tier in tiers:
                # The reference runs first: its output is the one every build must match.
                runs = [([build, *TIERS[tier]], None) for build in builds]
                if reference:
                    env, flags = REFERENCE_MODES[args.js].get(tier, ({}, []))
                    runs.insert(0, ([reference, *flags], env))
                if args.metric == "cpu":
                    first = [per_iteration([base], cmd, env, want, "cpu") for cmd, env in runs]
                    estimates = [v[0] for v in first if not isinstance(v, str)]
                    pairs = [(base[0], program(sized(estimates, args.seconds)))] * args.repeat if estimates else []
                    values = [v if isinstance(v, str) else per_iteration(pairs, cmd, env, want, "cpu")
                              for v, (cmd, env) in zip(first, runs)]
                else:
                    values = [per_iteration([base, base], cmd, env, want, "instructions") for cmd, env in runs]
                cells = [cell(v, args.metric) for v in values]
                if reference:
                    cells.append(cells.pop(0))
                print(f"| {op} | {tier} | " + " | ".join(cells) + " |", flush=True)


if __name__ == "__main__":
    main()
