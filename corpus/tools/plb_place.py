"""Where x2 would rank on Programming Language Benchmarks, placed by running the neighbours here.

Usage: plb_place.py [PROBLEM ...] [--lang js,py] [--x2 PATH] [--runs N] [--fresh]

For each problem ``micro_plb`` pins (PLB's first timing input) and each language, x2 runs the
pinned programs as PLB runs them: a fresh process with x2's defaults, best wall time of ``--runs``
after a checked run. PLB's published rows for that input, sorted by time, are filtered to the
entries this machine can build and run (Go, Rust, C, C++, Zig, Java, Swift, Lua, LuaJIT, bun,
deno, node, and CPython of PLB's minor version); a binary search runs the middle candidate the same
way and keeps the half x2 falls in, until x2 sits between two adjacent candidates. A candidate that
fails to build, run, or print x2's output is dropped. The bracket is the published-rank window
those runs prove; ``~rank`` interpolates inside it with the two bracketing candidates' published ÷
local time ratio. Candidate times are cached in ``target/plb-place/times.json`` (``--fresh``
clears them); x2 is always measured again.

Caveats: this machine is not PLB's runner (architecture, OS, core count, toolchain versions), so
the ratio between neighbours is what carries over; entries whose toolchains are missing here
widen the bracket.
"""

import argparse
import json
import math
import os
import re
import shutil
import subprocess
import sys
import time
import urllib.request
from dataclasses import dataclass
from pathlib import Path

import bench
import micro_plb
import oracle
import plb_standing
from micro_worker import FORK

RAW = f"https://raw.githubusercontent.com/hanabi1224/Programming-Language-Benchmarks/{{rev}}/bench"
WORK = oracle.ROOT / "target" / "plb-place"
HOMEBREW = Path("/opt/homebrew")
# (engine of PLB's runtime column, file extension) → how this script builds and runs it.
KINDS = {
    ("go", "go"): "go", ("rustc", "rs"): "rust", ("gcc", "c"): "c", ("clang", "c"): "c",
    ("zigcc", "c"): "c", ("g++", "cpp"): "cpp", ("clang++", "cpp"): "cpp", ("zig", "zig"): "zig",
    ("openjdk", "java"): "java", ("luajit", "lua"): "luajit", ("lua", "lua"): "lua",
    ("swift", "swift"): "swift", ("bun", "js"): "bun", ("deno", "ts"): "deno",
    ("node", "js"): "node", ("cpython", "py"): "cpython",
}
INTERPRETED = {"bun": ["bun", "run"], "node": ["node"], "deno": ["deno", "run", "-A"],
               "luajit": ["luajit"], "lua": ["lua"]}


@dataclass
class Row:
    """One published result: rank (1-based), source file, published ms, runtime column."""

    rank: int
    code: str
    ms: float
    runtime: str

    @property
    def kind(self) -> str | None:
        return KINDS.get((self.runtime.split()[0], self.code.rsplit(".", 1)[-1]))

    def label(self) -> str:
        return f"#{self.rank} {self.runtime.split()[0]} {self.code} {self.ms:g} ms"


class Times:
    """Best wall seconds of each candidate (None: unrunnable), persisted between runs."""

    def __init__(self, fresh: bool) -> None:
        self.path = WORK / "times.json"
        self.data: dict[str, float | None] = {}
        if self.path.exists() and not fresh:
            self.data = json.loads(self.path.read_text())

    def save(self) -> None:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.path.write_text(json.dumps(self.data, indent=1, sort_keys=True))


def fetch(relative: str, dest: Path) -> Path | None:
    """``bench/relative`` at the pinned revision, else on main (PLB's published run may postdate it)."""
    if dest.exists():
        return dest
    dest.parent.mkdir(parents=True, exist_ok=True)
    for rev in (micro_plb.REV, "main"):
        try:
            with urllib.request.urlopen(f"{RAW.format(rev=rev)}/{relative}", timeout=30) as response:
                dest.write_bytes(response.read())
            return dest
        except OSError:
            continue
    return None


def run(cmd: list[str], cwd: Path, env: dict[str, str], timeout: float) -> tuple[float | None, str]:
    """Wall seconds and stdout, or None and the error tail."""
    start = time.perf_counter()
    try:
        done = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=timeout, env=env)
    except (subprocess.TimeoutExpired, OSError) as error:
        return None, str(error)[-200:]
    elapsed = time.perf_counter() - start
    if done.returncode or not done.stdout.strip():
        return None, (done.stderr or done.stdout).decode(errors="replace")[-200:]
    return elapsed, "\n".join(line.rstrip() for line in done.stdout.decode(errors="replace").strip().splitlines())


def best(cmd: list[str], cwd: Path, env: dict[str, str], runs: int, timeout: float,
         expected: str | None) -> tuple[float | None, str]:
    """Best of ``runs`` after a checked run whose output must equal ``expected`` (when given).
    Every timed run must print the same; one that does not (a truncated or failed run) is
    reported and not counted."""
    first, out = run(cmd, cwd, env, timeout)
    if first is None:
        return None, out
    if expected is not None and out != expected:
        return None, f"output differs: {out[:80]!r}"
    times = []
    for _ in range(runs):
        seconds, again = run(cmd, cwd, env, timeout)
        if seconds is not None and again == out:
            times.append(seconds)
        else:
            print(f"    warning: a timed run of {' '.join(cmd[:2])} printed something else; not counted", flush=True)
    return min(times, default=first), out


def javac_release() -> str:
    found = subprocess.run(["javac", "-version"], capture_output=True, text=True, check=False)
    match = re.search(r"(\d+)", found.stdout + found.stderr)
    return match[1] if match else "17"


class Builder:
    """Builds and runs one published entry; ``None`` when this machine cannot."""

    def __init__(self, cpython: str | None) -> None:
        self.cpython = cpython

    def command(self, problem: str, row: Row) -> tuple[list[str], Path, dict[str, str]] | None:
        kind = row.kind
        work = WORK / "build" / problem / f"{row.code}.{kind}"
        source = fetch(f"algorithm/{problem}/{row.code}", work / "src" / row.code)
        if source is None or kind is None:
            return None
        rundir = self.rundir(problem)
        env = {"PYTHONINTMAXSTRDIGITS": "0"} if problem == "edigits" else {}
        if kind == "cpython":
            if self.cpython is None:
                return None
            argv = [str(source), *self.args(problem)]
            if (problem, Path(row.code).stem) in micro_plb.FORK and sys.platform == "darwin":
                argv = ["-c", FORK.format(argv=argv)]
            return [self.cpython, *argv], rundir, env
        if kind in INTERPRETED:
            return [*INTERPRETED[kind], str(source), *self.args(problem)], rundir, env
        exe = work / "app"
        if not (work / ".built").exists() and not self.build(kind, source, work, exe):
            return None
        if kind == "java":
            return ["java", "--enable-preview", "--add-modules", "jdk.incubator.vector",
                    "-cp", str(work / "classes"), "app", *self.args(problem)], rundir, env
        return [str(exe), *self.args(problem)], rundir, env

    @staticmethod
    def args(problem: str) -> list[str]:
        return list(micro_plb.programs([problem], ["py"])[0].args)

    @staticmethod
    def rundir(problem: str) -> Path:
        """The pinned problem directory's files (inputs such as json-serde's sample) plus the
        certificates PLB's Go and Rust servers expect beside the binary."""
        rundir = WORK / "run" / problem
        if not rundir.exists():
            rundir.mkdir(parents=True)
            for item in (micro_plb.CACHE / problem).iterdir():
                (rundir / item.name).symlink_to(item)
            for name in ("cert.pem", "key.pem"):
                fetched = fetch(f"include/go/{name}", WORK / "include" / "go" / name)
                if fetched and not (rundir / name).exists():
                    shutil.copy(fetched, rundir / name)
        return rundir

    def build(self, kind: str, source: Path, work: Path, exe: Path) -> bool:
        b = work / "b"
        shutil.rmtree(b, ignore_errors=True)
        b.mkdir(parents=True)
        if kind == "go":
            shutil.copy(source, b / "app.go")
            mod = fetch("include/go/go.mod", WORK / "include" / "go" / "go.mod")
            if mod is None:
                return False
            shutil.copy(mod, b / "go.mod")
            steps = [["go", "mod", "tidy"], ["go", "build", "-o", str(exe)]]
        elif kind == "rust":
            # One shared crate: PLB's manifest pulls its whole dependency set once.
            b = WORK / "rust"
            (b / "src").mkdir(parents=True, exist_ok=True)
            manifest = fetch("include/rust/Cargo.toml", WORK / "include" / "rust" / "Cargo.toml")
            if manifest is None:
                return False
            shutil.copy(manifest, b / "Cargo.toml")
            shutil.copy(source, b / "src" / "main.rs")
            steps = [["cargo", "build", "--release", "--quiet"], ["cp", str(b / "target/release/_app"), str(exe)]]
        elif kind in ("c", "cpp"):
            name = "app.c" if kind == "c" else "app.cpp"
            shutil.copy(source, b / name)
            text = source.read_text(errors="replace")
            # PLB's app.rsp flags, with the host CPU for -march=broadwell.
            flags = ["-pipe", "-O3", "-fomit-frame-pointer", "-mcpu=native", "-pthread", "-o", str(exe), name]
            if kind == "cpp":
                flags = ["-std=c++20", *flags]
            if "omp" in text:
                flags = ["-Xpreprocessor", "-fopenmp", f"-I{HOMEBREW}/opt/libomp/include", *flags,
                         f"-L{HOMEBREW}/opt/libomp/lib", "-lomp"]
            for needle, libs in (("gmp", ["-lgmp"]), ("pcre", ["-lpcre2-8", "-lpcre"])):
                if needle in text:
                    flags = [f"-I{HOMEBREW}/include", *flags, f"-L{HOMEBREW}/lib", *libs]
            steps = [["clang" if kind == "c" else "clang++", *flags, "-lm"]]
        elif kind == "zig":
            shutil.copy(source, b / "app.zig")
            steps = [["zig", "build-exe", "-O", "ReleaseFast", "-lc", "app.zig", f"-femit-bin={exe}"]]
        elif kind == "java":
            shutil.copy(source, b / "app.java")
            steps = [["javac", "--release", javac_release(), "--enable-preview", "--add-modules",
                      "jdk.incubator.vector", "-d", str(work / "classes"), "app.java"]]
        elif kind == "swift":
            shutil.copy(source, b / "main.swift")
            steps = [["swiftc", "-Ounchecked", "-o", str(exe), "main.swift"]]
        else:
            return False
        for step in steps:
            if shutil.which(step[0]) is None:
                return False
            try:
                done = subprocess.run(step, cwd=b, capture_output=True, timeout=900)
            except subprocess.TimeoutExpired:
                return False
            if done.returncode:
                return False
        (work / ".built").write_text("ok")
        return True


def published_rows(problem: str) -> list[Row]:
    label = micro_plb.INPUTS[problem]
    tables = plb_standing.published(problem)
    if label not in tables:
        oracle.die(f"PLB's {problem} page has no input {label!r}; it lists {', '.join(tables)}")
    timed = sorted((entry for entry in tables[label] if entry.ms), key=lambda entry: entry.ms or 0.0)
    return [Row(rank, entry.code, entry.ms or 0.0, entry.runtime) for rank, entry in enumerate(timed, 1)]


def local_cpython(rows: list[Row]) -> str | None:
    versions = {row.runtime.split()[1] for row in rows if row.runtime.startswith("cpython ")}
    if not versions:
        return None
    minor = ".".join(sorted(versions)[0].split(".")[:2])
    found = subprocess.run(["uv", "python", "find", minor], capture_output=True, text=True, check=False)
    return found.stdout.strip() or None


@dataclass
class Placement:
    problem: str
    variant: str
    x2_ms: float
    rows: list[Row]
    faster: tuple[Row, float | None] | None  # the nearest run candidate x2 is slower than, with its local ms
    slower: tuple[Row, float | None] | None  # the nearest run candidate x2 beats
    compared: list[tuple[Row, float]]

    @property
    def bracket(self) -> tuple[int, int]:
        low = self.faster[0].rank + 1 if self.faster else 1
        high = self.slower[0].rank if self.slower else len(self.rows) + 1
        return low, high

    @property
    def estimate(self) -> tuple[float, int]:
        """Published-scale ms and rank, from the bracketing candidates' published ÷ local ratio."""
        ratios = [pair[0].ms / pair[1] for pair in (self.faster, self.slower) if pair and pair[1]]
        factor = math.exp(sum(map(math.log, ratios)) / len(ratios)) if ratios else 1.0
        ms = self.x2_ms * factor
        low, high = self.bracket
        rank = min(max(1 + sum(1 for row in self.rows if row.ms < ms), low), high)
        return ms, rank


def place(problem: str, lang: str, x2: bench.Impl, times: Times, builder: Builder,
          runs: int, timeout: float) -> Placement | str:
    rows = published_rows(problem)
    mine = []
    expected = None
    for program in micro_plb.programs([problem], [lang]):
        argv, env = program.fresh_process(x2)
        seconds, out = best([*x2.cmd, *argv], program.cwd, {**bench.bench_env(x2), **env}, runs, timeout, expected)
        if seconds is None:
            return f"x2 {program.name}: {out}"
        expected = out
        mine.append((seconds * 1e3, program.name))
    x2_ms, variant = min(mine)
    candidates = [row for row in rows if row.kind]
    lo, hi = 0, len(candidates) - 1
    compared: list[tuple[Row, float]] = []
    local: dict[int, float] = {}
    while lo <= hi:
        mid = (lo + hi) // 2
        row = candidates[mid]
        key = f"{problem}/{row.code}/{row.runtime.split()[0]}"
        if key not in times.data:
            built = builder.command(problem, row)
            seconds = None
            if built:
                cmd, cwd, env = built
                seconds, _ = best(cmd, cwd, {**bench.timing_env(), **env}, runs, timeout, expected)
            times.data[key] = seconds
            times.save()
        seconds = times.data[key]
        if seconds is None:
            candidates.pop(mid)
            hi -= 1
            continue
        local[row.rank] = seconds * 1e3
        compared.append((row, seconds * 1e3))
        if x2_ms < seconds * 1e3:
            hi = mid - 1
        else:
            lo = mid + 1
    faster = (candidates[hi], local.get(candidates[hi].rank)) if hi >= 0 else None
    slower = (candidates[lo], local.get(candidates[lo].rank)) if lo < len(candidates) else None
    return Placement(problem, variant, x2_ms, rows, faster, slower, compared)


def main() -> int:
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Place x2 in PLB's published rankings by running neighbours here.")
    parser.add_argument("problems", nargs="*", help="problems (default: every pinned problem of the language)")
    parser.add_argument("--lang", default="js,py", help="comma list of js, py (default both)")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--runs", type=int, default=5, help="timed runs per program after the checked one")
    parser.add_argument("--timeout", type=float, default=120.0)
    parser.add_argument("--fresh", action="store_true", help="forget cached candidate times")
    args = parser.parse_args()
    x2_path = Path(args.x2) if Path(args.x2).is_absolute() else oracle.ROOT / args.x2
    if not os.access(x2_path, os.X_OK):
        oracle.die(f"{oracle.rel(x2_path)} does not exist; build it with `cargo build --release -p cli`")
    x2 = bench.Impl("x2", [str(x2_path)], [])
    times = Times(args.fresh)
    for lang in [lang.strip() for lang in args.lang.split(",") if lang.strip()]:
        problems = args.problems or list(micro_plb.SOURCES[lang])
        problems = [problem for problem in problems if problem in micro_plb.SOURCES[lang]]
        builder = Builder(local_cpython(published_rows("helloworld")))
        print(f"\n{lang}: x2 defaults, fresh process, best of {args.runs}; ranks among PLB's published rows\n")
        header = ["problem", "x2 here", "~rank (bracket)", "PLB #10", "need ×", "after", "before"]
        table = []
        top = 0
        for problem in problems:
            result = place(problem, lang, x2, times, builder, args.runs, args.timeout)
            if isinstance(result, str):
                table.append([problem, "–", "failed", "", "", result[:60], ""])
                continue
            ms, rank = result.estimate
            low, high = result.bracket
            tenth = result.rows[min(9, len(result.rows) - 1)].ms
            top += rank <= 10
            after = result.rows[rank - 2].label() if rank >= 2 else "–"
            before = result.rows[rank - 1].label() if rank - 1 < len(result.rows) else "–"
            table.append([result.variant, f"{result.x2_ms:.1f} ms", f"~{rank} ({low}–{min(high, len(result.rows))}) of {len(result.rows)}",
                          f"{tenth:g} ms", "—" if ms <= tenth else f"{ms / tenth:.2f}", after, before])
            print(f"  {result.variant:<18} here {result.x2_ms:7.1f} ms  ~#{rank}  compared: "
                  + "; ".join(f"{row.label()} here {t:.1f}" for row, t in result.compared), flush=True)
        print()
        print("\n".join(plb_standing.render(header, table)))
        print(f"\n{top}/{len(problems)} problems at an estimated rank ≤ 10.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
