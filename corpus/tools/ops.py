"""Instructions per JavaScript operation: x2 in each tier against bun or node in the matching mode.

Usage: ops.py [OP ...] [--x2 PATH ...] [--js bun|node|none] [--tiers interp,baseline,jit,default]

Each OP (default: all of ``OPS``; a name selects every op it is a prefix of) is a loop of N1 and
of N2 iterations in a fresh process. (count(N2) - count(N1)) / (N2 - N1) is the cost of one
iteration, the loop's own increment and compare included; start-up and JIT compilation cancel.
Counts are user-mode instructions retired: ``/usr/bin/time -l`` on macOS, ``perf stat`` on
Linux. They do not depend on machine load, so builds compare on a busy machine; each cell is the
smaller of two measurements, since JIT and GC timing still move them by a few instructions.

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
import subprocess
import sys
import tempfile
from pathlib import Path

N1, N2 = 200_000, 1_200_000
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


def count(cmd, env=None):
    """User-mode instructions `cmd` retired and its stdout, or (None, output) when it failed."""
    env = {**os.environ, **(env or {})}
    if sys.platform == "darwin":
        p = subprocess.run(["/usr/bin/time", "-l", *cmd], capture_output=True, text=True, env=env)
        m = re.search(r"(\d+)\s+instructions retired", p.stderr)
    else:
        with tempfile.NamedTemporaryFile("r", suffix=".perf") as stat:
            p = subprocess.run(["perf", "stat", "-x,", "-e", "instructions:u", "-o", stat.name, *cmd],
                               capture_output=True, text=True, env=env)
            m = re.search(r"^(\d+),[^\n]*instructions", stat.read(), re.M)
    return (int(m.group(1)) if m and p.returncode == 0 else None), p.stdout


def label(path):
    """Column title of an x2 build: the checkout holding `target/<profile>/x2`, else the path."""
    parts = Path(path).resolve().parts
    return parts[-4] if len(parts) >= 4 and parts[-3] == "target" else path


def per_iteration(files, cmd, env, want):
    """Instructions of one iteration (best of two), or `WRONG`/`FAILED`."""
    best = None
    for _ in range(2):
        counts = []
        for path, n in files:
            c, out = count([*cmd, path], env)
            if c is None:
                return "FAILED"
            if want.get(n) is None:
                want[n] = out
            elif out != want[n]:
                return "WRONG"
            counts.append(c)
        value = (counts[1] - counts[0]) / (N2 - N1)
        best = value if best is None else min(best, value)
    return f"{best:.0f}"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("ops", nargs="*", help="op names or prefixes (default: all)")
    parser.add_argument("--x2", action="append", help="x2 build (repeatable; default target/release/x2)")
    parser.add_argument("--js", choices=("bun", "node", "none"), default="node", help="reference runtime")
    parser.add_argument("--tiers", default=",".join(TIERS), help="comma list of " + ", ".join(TIERS))
    args = parser.parse_args()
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
    print("| op | tier | " + " | ".join(titles) + " |")
    print("|---|---|" + "---|" * len(titles), flush=True)
    with tempfile.TemporaryDirectory(prefix="ops-") as work:
        for op in ops:
            files = []
            for n in (N1, N2):
                path = os.path.join(work, f"{re.sub(r'[^a-z]', '_', op.lower())}_{n}.js")
                Path(path).write_text(source(op, n))
                files.append((path, n))
            want = {}
            for tier in tiers:
                cells = []
                if reference:
                    env, flags = REFERENCE_MODES[args.js].get(tier, ({}, []))
                    ref = per_iteration(files, [reference, *flags], env, want)
                for build in builds:
                    cells.append(per_iteration(files, [build, *TIERS[tier]], None, want))
                if reference:
                    cells.append(ref)
                print(f"| {op} | {tier} | " + " | ".join(cells) + " |", flush=True)


if __name__ == "__main__":
    main()
