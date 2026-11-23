"""Where x2 would stand on Programming Language Benchmarks against V8 and LuaJIT.

Usage: plb_standing.py [PROBLEM[/VARIANT] ...] [--impl default] [--x2 PATH] [--runs N] [--timeout S]

Fetches the published results (https://programming-language-benchmarks.vercel.app) for the
problems ``micro_plb`` pins, at the same first timing input, and measures x2's speedup over
CPython twice:

* harness: ``micro.py``'s warm-worker eval time against the pinned oracle. Startup and imports
  are excluded, and multiprocessing programs count only the parent's CPU (marked ``†``).
* end to end: best wall time of fresh processes against a local CPython of the published minor
  version. Like PLB's own timing, this includes startup, imports, child processes and teardown.

Each estimate divides PLB's CPython time for the same program by a speedup and keeps the best
variant. The verdict compares the end-to-end estimate with the fastest V8 runtime (node or deno)
and with LuaJIT: ``×`` is their published time ÷ x2's estimate, above 1 when x2 would win. The
estimates assume x2's speedup over CPython carries over from this machine to PLB's.
"""

import argparse
import math
import platform
import re
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from html.parser import HTMLParser
from pathlib import Path
from urllib.request import urlopen

import bench
import micro
import micro_plb
import oracle
from micro_worker import Program

SITE = "https://programming-language-benchmarks.vercel.app/problem/"
RIVALS = {"V8": ("node", "deno"), "LuaJIT": ("luajit",)}
# The upstream multiprocessing programs rely on children inheriting the parent's state (fork).
# On Linux CPython 3.13 forks by default; x2 keeps 3.15's forkserver default, and its PLB entry
# selects fork with this variable (ADR 0169). macOS's default spawn breaks the programs, so there
# every interpreter is told to fork.
X2_FORK = {"X2_MP_START_METHOD": "fork"}
FORK = ("import multiprocessing,runpy,sys;multiprocessing.set_start_method('fork');"
        "sys.argv={argv!r};runpy.run_path(sys.argv[0],run_name='__main__')")
TIME = re.compile(r"([\d.]+)\s*(µs|us|ms|s)")
SCALE = {"µs": 1e-3, "us": 1e-3, "ms": 1.0, "s": 1e3}


@dataclass(frozen=True)
class Entry:
    """One published result: source file (``1.py``, ``6-m.js``), wall time, runtime (``node 24.4.1``)."""

    code: str
    ms: float | None
    runtime: str

    @property
    def engine(self) -> str:
        """``cpython``, ``node``, ``luajit``, …"""
        return self.runtime.partition(" ")[0]


class Tables(HTMLParser):
    """A problem page's result rows, keyed by the text after its ``Input:`` headings."""

    def __init__(self) -> None:
        super().__init__()
        self.inputs: dict[str, list[Entry]] = {}
        self.current: list[Entry] | None = None
        self.text: list[str] | None = None
        self.cells: list[str] | None = None

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag in ("h3", "td"):
            self.text = []
        elif tag == "tr":
            self.cells = []

    def handle_data(self, data: str) -> None:
        if self.text is not None:
            self.text.append(data)

    def handle_endtag(self, tag: str) -> None:
        if tag in ("h3", "td") and self.text is not None:
            text = " ".join("".join(self.text).split())
            self.text = None
            if tag == "h3":
                label = text.removeprefix("Input:").strip() if text.startswith("Input:") else None
                self.current = None if label is None else self.inputs.setdefault(label, [])
            elif self.cells is not None:
                self.cells.append(text)
        elif tag == "tr" and self.cells is not None:
            # lang, code, time, stddev, peak-mem, time(user), time(sys), compiler/runtime
            if self.current is not None and len(self.cells) >= 8:
                found = TIME.fullmatch(self.cells[2])
                ms = float(found[1]) * SCALE[found[2]] if found else None
                self.current.append(Entry(self.cells[1], ms, self.cells[7]))
            self.cells = None


def published(problem: str) -> dict[str, list[Entry]]:
    """``problem``'s page, parsed; dies when the site is unreachable or the page has no tables."""
    url = SITE + problem
    try:
        with urlopen(url, timeout=30) as response:
            page = response.read().decode()
    except OSError as error:
        oracle.die(f"cannot fetch {url}: {error}")
    tables = Tables()
    tables.feed(page)
    if not tables.inputs:
        oracle.die(f"{url} has no result tables; the page layout changed")
    return tables.inputs


def fastest(entries: list[Entry], engines: tuple[str, ...]) -> Entry | None:
    """The quickest timed entry run by one of ``engines``."""
    timed = [entry for entry in entries if entry.engine in engines and entry.ms is not None]
    return min(timed, key=lambda entry: entry.ms or 0.0, default=None)


def local_cpython(entries: list[Entry]) -> tuple[str, str]:
    """PLB's CPython version and a local interpreter of the same minor version, via ``uv python find``."""
    versions = {entry.runtime.split()[1] for entry in entries if entry.engine == "cpython"}
    if len(versions) != 1:
        oracle.die(f"expected one published CPython version, found {sorted(versions) or 'none'}")
    version = versions.pop()
    minor = ".".join(version.split(".")[:2])
    found = subprocess.run(["uv", "python", "find", minor], capture_output=True, text=True, check=False)
    if found.returncode or not found.stdout.strip():
        oracle.die(f"no local CPython {minor} to compare with PLB's {version}; `uv python install {minor}`")
    return version, found.stdout.strip()


def pair(programs: list[Program], entries: list[Entry]) -> tuple[dict[str, Entry], str | None]:
    """PLB's CPython result for each program (by name) with the same file name, and a note on any fallback.

    A problem with one variant on each side pairs them even when upstream renamed the file after
    the pinned revision (knucleotide's ``3.py`` became ``3-m.py``).
    """
    cpython = {Path(entry.code).stem: entry for entry in entries if entry.engine == "cpython"}
    pairs = {program.name: cpython[program.path.stem] for program in programs if program.path.stem in cpython}
    if not pairs and len(programs) == 1 and len(cpython) == 1:
        entry, = cpython.values()
        return {programs[0].name: entry}, f"pinned {programs[0].path.name} compared with PLB's {entry.code}"
    return pairs, None


def end_to_end(program: Program, impls: list[bench.Impl], runs: int,
               timeout: float) -> tuple[list[float], str | None]:
    """Best wall seconds per implementation over ``runs`` fresh processes after an unscored check
    run, or a problem when a run fails or prints something other than the first run's stdout."""
    argv = [str(program.path), *program.args]
    if program.fork_workers and sys.platform == "darwin":
        argv = ["-c", FORK.format(argv=argv)]
    best = [math.inf] * len(impls)
    x2_env = X2_FORK if program.fork_workers else {}
    expected: bytes | None = None
    for lap in range(1 + runs):
        for column, impl in enumerate(impls):
            extra = {} if impl.is_oracle else x2_env
            got = bench.measure([*impl.cmd, *argv], timeout,
                                {**bench.bench_env(impl), **program.env, **extra}, cwd=program.cwd)
            where = f"{program.name} [{impl.cmd[0]}]"
            if got.timed_out or got.exit:
                status = "timed out" if got.timed_out else f"exit {got.exit}"
                return best, f"{where}: {status}: {got.stderr.decode(errors='replace')[-400:]}"
            if expected is None:
                expected = got.stdout
            elif got.stdout != expected:
                return best, f"{where}: printed {got.stdout[:200]!r}, expected {expected[:200]!r}"
            if lap:
                best[column] = min(best[column], got.seconds)
    return best, None


def ms(value: float) -> str:
    """Milliseconds with one decimal below 10, whole above."""
    return f"{value:.1f}" if value < 10 else f"{value:.0f}"


def scaled(pairs: dict[str, Entry], speedups: dict[str, float | None]) -> list[tuple[float, str]]:
    """``PLB CPython time ÷ speedup`` and the file, for each paired program with both."""
    return [(entry.ms / speedup, entry.code) for name, entry in pairs.items()
            if entry.ms and (speedup := speedups.get(name))]


def cell(found: list[tuple[float, str]], several: bool) -> str:
    """The best time, naming its file when the problem has several variants."""
    if not found:
        return "–"
    value, code = min(found)
    return f"{ms(value)} {code}" if several else ms(value)


def verdict(x2_ms: float | None, rivals: dict[str, Entry | None]) -> str:
    """``2× ahead``, ``ahead`` or ``behind`` the slowest-beaten rival, with each rival's ×."""
    if x2_ms is None:
        return "no estimate"
    present = {name: entry.ms / x2_ms for name, entry in rivals.items() if entry and entry.ms}
    if not present:
        return "no V8/LuaJIT entry"
    worst = min(present.values())
    word = "2× ahead" if worst >= 2 else "ahead" if worst >= 1 else "behind"
    return f"{word}: " + ", ".join(f"{name} {micro.times(ratio)}" for name, ratio in present.items())


def render(header: list[str], rows: list[list[str]]) -> list[str]:
    """A Markdown table padded to align in a terminal."""
    widths = [max(len(row[column]) for row in [header, *rows]) for column in range(len(header))]
    def line(cells: list[str]) -> str:
        return "| " + " | ".join(cell.ljust(width) for cell, width in zip(cells, widths)) + " |"
    return [line(header), "|" + "|".join("-" * (width + 2) for width in widths) + "|", *map(line, rows)]


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Estimated PLB standing of x2 against V8 and LuaJIT.")
    parser.add_argument("programs", nargs="*", help="upstream problems or problem/variant; default: all")
    x2_impls = [name for name in bench.IMPLS if name not in ("oracle", bench.NO_HOT)]
    parser.add_argument("--impl", default="default", choices=x2_impls,
                        help="x2 configuration (default: x2's own defaults, as PLB runs it)")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--runs", type=int, default=7, help="timed runs per implementation and phase (best is kept)")
    parser.add_argument("--timeout", type=float, default=120.0, help="seconds allowed per run")
    args = parser.parse_args()
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("--timeout must be positive and finite")
    runs = max(1, args.runs)

    programs = micro_plb.programs(args.programs, ["py"])
    problems = list(dict.fromkeys(program.path.parent.name for program in programs))
    with ThreadPoolExecutor(len(problems)) as pool:
        pages = dict(zip(problems, pool.map(published, problems)))
    tables = {}
    for problem in problems:
        label = micro_plb.INPUTS[problem]
        if label not in pages[problem]:
            oracle.die(f"PLB's {problem} page has no input {label!r}; it lists {', '.join(pages[problem])}")
        tables[problem] = pages[problem][label]
    version, reference = local_cpython([entry for entries in tables.values() for entry in entries])
    oracle_impl, x2 = bench.make_impls(f"oracle,{args.impl}", args.x2)

    try:
        board = micro.measure_table([oracle_impl, x2], programs, runs, "cpu", args.timeout)
        harness = {row.program.name: board.ratio(row, 1) for row in board.rows}
        failures = list(board.problems)
        print(f"\nend to end: best wall time of {runs} fresh processes, CPython {version.rsplit('.', 1)[0]} "
              f"({reference}) vs {x2.label}", flush=True)
        whole: dict[str, float | None] = {}
        for program in programs:
            best, problem = end_to_end(program, [bench.Impl("oracle", [reference], []), x2], runs, args.timeout)
            whole[program.name] = None if problem else best[0] / best[1]
            if problem:
                failures.append(problem)
                print(f"  {program.name:<18} failed", flush=True)
            else:
                cpython, mine = (micro.duration(int(seconds * 1e9)) for seconds in best)
                print(f"  {program.name:<18} {cpython:>9} {mine:>9}  {micro.times(best[0] / best[1])}", flush=True)
    except KeyboardInterrupt:
        return 130

    header = ["problem", "CPython (PLB)", "x2 est. harness", "x2 est. end-to-end",
              "best V8", "LuaJIT", "verdict"]
    rows, notes = [], []
    for problem in problems:
        entries, mine = tables[problem], [program for program in programs if program.path.parent.name == problem]
        pairs, note = pair(mine, entries)
        if note:
            notes.append(f"{problem}: {note}")
        if pairs and not any(entry.ms for entry in pairs.values()):
            notes.append(f"{problem}: PLB lists no CPython time, so nothing can be estimated")
        several = len(mine) > 1
        rough = scaled(pairs, harness)
        forked = {pairs[program.name].code for program in mine if program.fork_workers and program.name in pairs}
        e2e = scaled(pairs, whole)
        rivals = {name: fastest(entries, engines) for name, engines in RIVALS.items()}
        rows.append([problem, cell([(entry.ms, entry.code) for entry in pairs.values() if entry.ms], several),
                     cell(rough, several) + (" †" if rough and min(rough)[1] in forked else ""),
                     cell(e2e, several),
                     *(f"{ms(entry.ms or 0)} {entry.engine} {entry.code}" if entry else "–" for entry in rivals.values()),
                     verdict(min(e2e)[0] if e2e else None, rivals)])
    print()
    print("\n".join(render(header, rows)))
    print(f"\ntimes in ms at PLB's first input; PLB runs CPython {version}, this machine is "
          f"{platform.system()} {platform.machine()}. × = rival's PLB time ÷ x2's end-to-end estimate.")
    if any(program.fork_workers for program in programs):
        print("† harness ratio counts only the parent process's CPU; multiprocessing work is missing")
    for note in notes:
        print(f"note: {note}")
    for failure in failures:
        print(f"error: {failure}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
