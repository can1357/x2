"""Live table of micro-benchmarks: x2 against the pinned CPython and node (or bun), filled in as results arrive.

Usage: micro.py [NAME|PATH ...] [--lang py,js,ts] [--js node|bun] [--plb | --ben [--scale F]]
                [--impls oracle,static,turbo] [--x2 PATH] [--runs N | --fast]
                [--metric instructions|cpu|wall]
                [--timeout S]

``--lang`` (default ``py``) picks the languages: ``py`` (``.py``), ``js`` (``.js``) and ``ts``
(``.ts``). NAME is a snippet in ``bench/micro/`` (``call`` for ``bench/micro/call.py``, and
``bench/micro/call.js`` with ``--lang=py,js``) or a kernel in ``bench/``, found in each language
that has it; ``call.js`` names the JavaScript one alone. PATH is any program, run in the language
of its suffix. Default: every snippet of those languages in ``bench/micro/`` except those in
``NOT_DEFAULT`` (still runnable by name). With ``--plb``, run the pinned Programming Language
Benchmarks suites of those languages (``py`` and ``js``) instead. Positional names then select
upstream problems or variants (``nbody`` or ``nbody/2``); no names selects the full suites.
With ``--ben``, run the Python data structure suite of https://ben-chmarks.com/gemini-neon
(``micro_ben``) instead: one row per test case at the published entry counts times ``--scale``;
``btree`` selects a structure's ten cases, ``btree/get_hit`` one. Its drivers time their own loop
of operations, and those rows report that duration instead of the execution time. Each check
and sample runs its case twice in a fresh process, a discarded warm-up and then the timed
repetition, as the site runs each case. The worker stands in for the drivers' clock
(``micro_worker.Program.timing``): counting instructions, a row counts the timed repetition's
region; under ``--metric=cpu`` the drivers report CPU time; under ``--metric=wall`` their own
elapsed time, with ``--runs`` defaulting to the site's 2 timed repetitions.

The oracle column runs Python under the pinned CPython and JavaScript and TypeScript under
``node`` from PATH, as ``node FILE`` would: a CommonJS module, TypeScript with its types
stripped. Interpreter-only x2 implementations compare against ``node --jitless``; implementations
with either compilation tier enabled compare against normal node. Mixed-tier tables measure both
Node modes once per round for each JS/TS program and display the timings as jitless/JIT.
``--js=bun`` puts ``bun`` from PATH in node's place (TypeScript through Bun's transpiler), its
JIT turned off with ``BUN_JSC_useJIT=0`` where node would get ``--jitless``.
Python always uses one CPython reference. The default compares x2 static (both compilation
tiers off) and x2 turbo (both on). x2 runs
every language as ``x2 FILE`` does. With several languages, rows are grouped
by language and named with its suffix (``call.py``, ``call.js``), and each language gets its own
``frontend`` and ``geomean`` rows: a summary never mixes two references.

One worker per implementation receives each program’s source bytes. After a correctness
check, the workers take turns compiling and executing the source ``--runs`` more times, each time
in a fresh ``__main__`` namespace (a fresh module function under node). Each worker measures
compilation (parse + bytecode compilation of the source in memory: no file read, no code cache,
and under node a text V8's compilation cache has not seen, so every sample parses afresh, inner
functions lazily as V8 does) and execution separately; node's execution lasts until its event
loop drains. Each program row shows its least execution cost. The ``frontend`` row sums the least
compilation costs across programs; its multiplier compares those totals. The geometric mean
compares execution alone.

``--metric`` picks the cost. ``instructions`` (the default, but for ``--plb``) counts the
instructions the worker process retires in each phase (``counters.Live``, read at handshakes
``micro_worker`` describes): every thread, user and kernel mode, as macOS always counts and
Linux does when the kernel allows it (``perf_event_paranoid`` ≤ 1, root or ``CAP_PERFMON``),
else user mode only; the table's title says which. Kernel mode carries the runtime's mmap,
munmap, mprotect and page-fault work, which a user-mode count hides.
One counted run reproduces to a fraction of a percent, so ``--runs`` defaults to 1, and
``--fast`` counts the check run itself (cold: quicker, less precise). Instructions say nothing
of how fast they run, and one runtime's instruction is not another's work, so the ``×`` against
CPython or node is a proxy. Clocks: ``cpu`` (user plus system time of the worker and of the
child processes it reaped; the default for ``--plb``, some of whose programs fork workers a
worker's counter does not see, so ``--plb`` refuses to count those) and ``wall`` (elapsed time)
keep the best of ``--runs`` (default 7; one timed run after the check with ``--fast``). No
metric includes interpreter startup or worker IPC beyond a fixed handshake.

Rows named ``import_*.py`` are cold-start rows (``micro_worker.Program.cold_start``): each
check and sample runs ``INTERPRETER FILE`` as a process of its own, so the imports it times
are cold in both runtimes (only the code caches are warm, from the check), and its cost is
the process's beyond the implementation's bare start (``-S -c pass``): ``site`` and the
program's imports, the sum ``-X importtime`` reports.

Every sample must succeed and print exactly the checking oracle's stdout. Workers persist across
programs, so imports may already be warm. PLB's HTTP server and ``--ben`` are the exceptions:
every runtime gets a fresh process for each check and sample. Prior samples cannot warm their
modules or JIT, and Python server threads do not survive the sample.

On a terminal the table fits its bars to the available width and follows the active program
on short screens. The final table includes every program. Piped output prints results as
each program finishes. Nothing is appended to ``bench/history.jsonl``: gates and status reports
use ``bench.py``.
"""

import argparse
import math
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from contextlib import ExitStack
from dataclasses import dataclass, field, replace
from datetime import datetime
from pathlib import Path

import bench
import counters
import oracle
from micro_worker import LANGS, RUNTIMES, Program, Sample, Worker, WorkerError, reference

MICRO = bench.BENCH / "micro"
# Snippets bound by the OS or memory system rather than the interpreter, so their ratio says
# little about x2: left out of the default run, still runnable by name.
NOT_DEFAULT = frozenset({
    "fork_exit",  # the cost of fork(2) itself
    "big_list_slice_store",  # page faults on fresh 40 MB buffers
})
# Python snippets whose rows time imports in a fresh process each run (cold-start rows).
COLD_PREFIX = "import_"
SPINNER = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
FPS = 12
TIME_WIDTH = 9
RATIO_WIDTH = 6
PROGRESS_WIDTH = 7
# Each side of the 1× mark fills at 2**OCTAVES (or its reciprocal).
MAX_HALF = 10
OCTAVES = 3.0
BOLD, DIM, RED, GREEN, YELLOW, CYAN = 1, 2, 31, 32, 33, 36
SGR = re.compile(r"(\x1b\[[0-9;]*m)")


class Style:
    """SGR colouring when enabled, plain text otherwise."""

    def __init__(self, enabled: bool) -> None:
        self.enabled = enabled

    def __call__(self, text: str, *codes: int) -> str:
        if not self.enabled or not codes:
            return text
        return f"\x1b[{';'.join(map(str, codes))}m{text}\x1b[0m"


@dataclass
class Cell:
    """One program under one implementation."""

    parse_cost: int | None = None
    eval_cost: int | None = None
    runs: int = 0
    error: str | None = None

    def record(self, sample: Sample) -> None:
        """Keep the independent least cost of each phase, not the validated output of each run."""
        if self.parse_cost is None or sample.parse_cost < self.parse_cost:
            self.parse_cost = sample.parse_cost
        if self.eval_cost is None or sample.eval_cost < self.eval_cost:
            self.eval_cost = sample.eval_cost
        self.runs += 1


@dataclass
class Row:
    """One program across every implementation; ``cells`` follow ``Board.impls``."""

    program: Program
    cells: list[Cell]
    active: int | None = None
    checked: bool = False
    done: bool = False


@dataclass
class Board:
    """What the table shows. The runner updates it and the display draws it, both under ``lock``.

    Oracle columns precede the x2 columns. The first serves Python and the primary mode of the
    ``js`` runtime; a second, when needed, serves only its jitless mode.
    """

    impls: list[bench.Impl]
    oracle_modes: tuple[bool, ...]
    rows: list[Row]
    runs: int  # measured runs after each check; 0 measures the check run itself
    metric: str
    x2: Path
    js: str
    style: Style
    bar_half: int = MAX_HALF
    padding: str = " "
    problems: list[str] = field(default_factory=list)
    started: float = field(default_factory=time.monotonic)
    lock: threading.Lock = field(default_factory=threading.Lock)
    built: datetime = field(init=False)
    langs: list[str] = field(init=False)
    references: list[str] = field(init=False)
    versus: str = field(init=False)

    def __post_init__(self) -> None:
        self.built = datetime.fromtimestamp(self.x2.stat().st_mtime)
        self.langs = list(dict.fromkeys(row.program.lang for row in self.rows))
        self.references = list(dict.fromkeys(reference(lang, self.js) for lang in self.langs))
        versions = []
        for name in self.references:
            version = reference_version(name)
            if name in RUNTIMES and True in self.oracle_modes:
                jitless = RUNTIMES[name].jitless
                version += f" and {name} {jitless}" if self.first_x2 == 2 else f" {jitless}"
            versions.append(version)
        self.versus = " and ".join(versions)

    @property
    def first_x2(self) -> int:
        """Index of the first x2 column, after the measured oracle modes."""
        return len(self.oracle_modes)

    def applies(self, lang: str, column: int) -> bool:
        """The additional jitless JavaScript column does not apply to Python rows."""
        return not (self.first_x2 == 2 and column == 1 and lang == "py")

    def reference_column(self, lang: str, column: int) -> int:
        """Select the oracle that matches the row's language and the x2 column's tier."""
        return int(self.first_x2 == 2 and lang != "py"
                   and self.impls[column].interpreter_only)

    def fail(self, row: Row, column: int, short: str, problem: str) -> None:
        """Mark a cell failed with ``short`` and report ``problem`` after the table."""
        row.cells[column].error = short
        self.problems.append(problem)

    def ratio(self, row: Row, column: int) -> float | None:
        """The reference's best evaluation cost divided by x2's, if both are nonzero."""
        base = row.cells[self.reference_column(row.program.lang, column)]
        mine = row.cells[column]
        if base.error or mine.error or not base.eval_cost or not mine.eval_cost:
            return None
        return base.eval_cost / mine.eval_cost

    def amount(self, cost: int) -> str:
        """A cost in the table's metric: an instruction count or a duration."""
        return counters.human(cost) if self.metric == "instructions" else duration(cost)

    def summary(self, title: str, lang: str) -> str:
        """A summary row's name: ``frontend``, or ``frontend js`` when the table holds several languages."""
        return f"{title} {lang}" if len(self.langs) > 1 else title

    @property
    def name_width(self) -> int:
        """Width of the first column: the longest program name or title."""
        return max(len("frontend"), *(len(self.summary("frontend", lang)) for lang in self.langs),
                   *(len(row.program.name) for row in self.rows))

    @property
    def ratio_width(self) -> int:
        """Width of the multiplier and its optional bar."""
        return RATIO_WIDTH + (2 + 2 * self.bar_half if self.bar_half else 0)

    def widths(self) -> list[int]:
        """Content widths: program, reference, one column per x2 implementation, and progress."""
        x2 = TIME_WIDTH + 1 + self.ratio_width
        reference = TIME_WIDTH if self.first_x2 == 1 else 2 * TIME_WIDTH + 3
        return [self.name_width, reference, *[x2] * (len(self.impls) - self.first_x2), PROGRESS_WIDTH]

    def fit(self, columns: int) -> None:
        """Spend spare columns on equal-sized bars; drop border padding before dropping the bars."""
        for padding in (" ", ""):
            self.padding, self.bar_half = padding, 0
            spare = (columns - self.width()) // (len(self.impls) - self.first_x2)
            self.bar_half = max(0, min(MAX_HALF, (spare - 2) // 2))
            if self.bar_half >= 3:
                break

    def width(self) -> int:
        """Visible width of a table line."""
        widths = self.widths()
        return sum(widths) + (1 + 2 * len(self.padding)) * len(widths) + 1

    def rule(self, left: str, middle: str, right: str) -> str:
        """A horizontal border drawn with the given corner and junction characters."""
        margin = 2 * len(self.padding)
        return self.style(left + middle.join("─" * (width + margin) for width in self.widths()) + right, DIM)

    def join(self, cells: list[str]) -> str:
        """One table line from padded cell contents."""
        bar = self.style("│", DIM)
        pad = self.padding
        return bar + bar.join(f"{pad}{cell}{pad}" for cell in cells) + bar

    def head(self) -> list[str]:
        """Title, legend, top border, column titles and the rule below them."""
        s = self.style
        when = self.built.strftime("%H:%M" if self.built.date() == datetime.now().date() else "%Y-%m-%d %H:%M")
        if self.metric == "instructions":
            runs = ("1 run, the check" if not self.runs else "1 run" if self.runs == 1
                    else f"fewest of {self.runs} runs")
            mode = "user+kernel" if counters.kernel_countable() else "user mode only"
            metric = f"instructions retired ({mode}, excludes child processes), {runs}"
        else:
            what = "CPU time (worker and reaped children)" if self.metric == "cpu" else "wall time"
            metric = f"{what}, best of {self.runs}"
        title = s(f" x2 vs {self.versus}", BOLD) + s(
            f" · {metric} · {oracle.rel(self.x2)} built {when}", DIM)
        references = "/".join(self.references)
        measured = "timed region" if any(row.program.timing for row in self.rows) else "eval"
        best = "" if self.runs <= 1 else "best "
        legend = s(f" programs = {measured} · frontend = Σ {best}parse+compile · × = {references} ÷ x2", DIM)
        reference = self.references[0] if len(self.references) == 1 else "reference"
        if self.first_x2 == 2:
            legend += s(" · JS/TS: jitless / JIT; interpreter-only × uses jitless", DIM)
            reference = f"{'jitless':>{TIME_WIDTH}} / {reference:>{TIME_WIDTH}}"
        header = [s("program".ljust(self.name_width), BOLD), s(reference.rjust(TIME_WIDTH), BOLD)]
        for impl in self.impls[self.first_x2:]:
            text = s(f"x2 {impl.name}".rjust(TIME_WIDTH + 1 + RATIO_WIDTH), BOLD)
            if half := self.bar_half:
                slow, fast = ("slower ", " faster") if half >= 7 else ("−", "+")
                text += s(f" {slow:>{half}}┊{fast:<{half}}", DIM)
            header.append(text)
        header.append(s("runs".ljust(PROGRESS_WIDTH), BOLD))
        return [title, legend, self.rule("┌", "┬", "┐"), self.join(header), self.rule("├", "┼", "┤")]

    def result_line(self, name: str, timings: list[str], ratios: list[float | None],
                    progress: str, *, final: bool) -> str:
        """Place program results and suite summaries on the same time and speedup axes."""
        comparisons = [f"{timing} {self.multiplier(ratio, final)}"
                       for timing, ratio in zip(timings[self.first_x2:], ratios, strict=True)]
        reference = timings[0]
        if self.first_x2 == 2:
            jitless = timings[1]
            separator = " / " if jitless.strip() or reference.strip() else "   "
            reference = f"{jitless}{separator}{reference}"
        return self.join([name, reference, *comparisons, progress])

    def row_line(self, row: Row, frame: int) -> str:
        """One program's best evaluation cost on each runtime."""
        name = row.program.name.ljust(self.name_width)
        if not row.done:
            name = self.style(name, BOLD if row.active is not None else DIM)
        timings = [self.time_cell(row, column, frame) for column in range(len(self.impls))]
        ratios = [self.ratio(row, column) for column in range(self.first_x2, len(self.impls))]
        return self.result_line(name, timings, ratios, self.progress(row), final=row.done)

    def time_cell(self, row: Row, column: int, frame: int) -> str:
        """Best evaluation cost; a spinner marks the active implementation."""
        s, cell = self.style, row.cells[column]
        if cell.error:
            return s(f"✗ {cell.error}"[:TIME_WIDTH].rjust(TIME_WIDTH), RED)
        if cell.eval_cost is None:
            text = "check" if row.active == column and not row.checked else "·"
        else:
            text = self.amount(cell.eval_cost)
        if row.active == column and len(text) < TIME_WIDTH:
            return s(SPINNER[frame % len(SPINNER)], CYAN) + s(text.rjust(TIME_WIDTH - 1), DIM)
        text = text.rjust(TIME_WIDTH)
        return text if row.done else s(text, DIM)

    def multiplier(self, ratio: float | None, final: bool) -> str:
        """Evaluation speedup, and its bar when there is room; dim until final."""
        s = self.style
        weight = BOLD if final else DIM
        text = s(times(ratio).rjust(RATIO_WIDTH), tone(ratio), weight) if ratio else " " * RATIO_WIDTH
        half = self.bar_half
        if not half:
            return text
        mark = s("┊", DIM)
        if not ratio:
            return f"{text} {' ' * half}{mark}{' ' * half}"
        cells = min(2 * half, round(abs(math.log2(ratio)) / OCTAVES * 2 * half))
        blocks = "█" * (cells // 2)
        codes = (tone(ratio),) if final else (tone(ratio), DIM)
        if ratio >= 1:
            return f"{text} {' ' * half}{mark}" + s((blocks + "▌" * (cells % 2)).ljust(half), *codes)
        return f"{text} " + s(("▐" * (cells % 2) + blocks).rjust(half), *codes) + mark + " " * half

    def progress(self, row: Row) -> str:
        s = self.style
        if row.done:
            failed = any(cell.error for cell in row.cells)
            return s(("✗" if failed else "✓").ljust(PROGRESS_WIDTH), RED if failed else GREEN)
        if row.active is None:
            return s("·".ljust(PROGRESS_WIDTH), DIM)
        if not row.checked:
            return s("check".ljust(PROGRESS_WIDTH), CYAN)
        runs = min((cell.runs for i, cell in enumerate(row.cells)
                    if not cell.error and self.applies(row.program.lang, i)), default=0)
        filled = round(runs / max(1, self.runs) * PROGRESS_WIDTH)
        return s("▰" * filled, CYAN) + s("▱" * (PROGRESS_WIDTH - filled), DIM)

    def foot(self) -> list[str]:
        """Per language, suite frontend totals over identical inputs, then execution geomeans, which
        exclude the frontend rows; never one summary over two reference interpreters."""
        frontends, geomeans = [], []
        for lang in self.langs:
            rows = [row for row in self.rows if row.program.lang == lang]
            frontends.append(self.frontend_line(rows, self.summary("frontend", lang)))
            geomeans.append(self.geomean_line(rows, self.summary("geomean", lang)))
        finished = sum(row.done for row in self.rows)
        return [*frontends, self.rule("├", "┼", "┤"), *geomeans, self.rule("└", "┴", "┘"), self.status(finished)]

    def frontend_line(self, rows: list[Row], name: str) -> str:
        """Best compilation costs of the finished ``rows``, summed per implementation."""
        s = self.style
        finished = [row for row in rows if row.done]
        lang = rows[0].program.lang
        times, totals = [], []
        for i in range(len(self.impls)):
            total = None
            if not finished or not self.applies(lang, i):
                text = s("·".rjust(TIME_WIDTH), DIM)
            elif failed := sum(bool(row.cells[i].error) or row.cells[i].parse_cost is None for row in finished):
                text = s(f"{failed} failed".rjust(TIME_WIDTH), RED)
            else:
                total = sum(row.cells[i].parse_cost for row in finished)
                text = self.amount(total).rjust(TIME_WIDTH)
            times.append(text)
            totals.append(total)
        ratios = []
        for i in range(self.first_x2, len(totals)):
            base, ns = totals[self.reference_column(lang, i)], totals[i]
            ratios.append(base / ns if base and ns else None)
        count = f"{len(finished)}/{len(rows)}".ljust(PROGRESS_WIDTH)
        return self.result_line(s(name.ljust(self.name_width), BOLD), times, ratios, s(count, DIM),
                                final=len(finished) == len(rows))

    def geomean_line(self, rows: list[Row], name: str) -> str:
        """Geometric mean of the evaluation ratios of finished ``rows``, with how many it covers."""
        s = self.style
        finished = [row for row in rows if row.done]
        counts = [" " * TIME_WIDTH] * self.first_x2
        means = []
        for column in range(self.first_x2, len(self.impls)):
            valid = [ratio for row in finished if (ratio := self.ratio(row, column)) is not None]
            counts.append(s(f"n={len(valid)}".rjust(TIME_WIDTH), DIM))
            means.append(bench.geomean(valid) if valid else None)
        return self.result_line(s(name.ljust(self.name_width), BOLD), counts, means,
                                " " * PROGRESS_WIDTH, final=True)

    def status(self, finished: int) -> str:
        """Progress, elapsed time and machine load, with a warning when the machine is busy."""
        s = self.style
        load, cpus = os.getloadavg()[0], os.cpu_count() or 1
        text = s(f" {finished}/{len(self.rows)} programs · {clock(time.monotonic() - self.started)}"
                 f" · load {load:.1f} on {cpus} CPUs", DIM)
        if load > cpus / 2 and self.metric != "instructions":
            text += s("  busy machine: repeat before comparing close results", YELLOW)
        return text

    def lines(self, frame: int, height: int | None = None) -> list[str]:
        """The full report, or a window following the active program within ``height`` lines."""
        head, foot = self.head(), self.foot()
        rows = self.rows
        if height is not None:
            capacity = max(1, height - len(head) - len(foot))
            active = next((i for i, row in enumerate(rows) if not row.done), len(rows) - 1)
            start = max(0, active + 1 - capacity)
            rows = rows[start:start + capacity]
        return head + [self.row_line(row, frame) for row in rows] + foot


class Display:
    """Draws a board: redrawn in place several times a second on a terminal, row by row elsewhere."""

    def __init__(self, board: Board, live: bool) -> None:
        self.board = board
        self.live = live
        self.height = 0
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self.refresh, daemon=True)

    def __enter__(self) -> "Display":
        if self.live:
            sys.stdout.write("\x1b[?25l")
            self.draw()
            self.thread.start()
        else:
            emit(self.board.head())
        return self

    def __exit__(self, *_: object) -> None:
        if self.live:
            self.stop.set()
            self.thread.join()
            self.draw(final=True)
            sys.stdout.write("\x1b[?25h")
            sys.stdout.flush()
        else:
            emit(self.board.foot())

    def finished(self, row: Row) -> None:
        """Print a completed row unless it already appears in the live table."""
        if not self.live:
            print(self.board.row_line(row, 0), flush=True)

    def refresh(self) -> None:
        """Redraw loop of the live display's thread."""
        while not self.stop.wait(1 / FPS):
            self.draw()

    def draw(self, *, final: bool = False) -> None:
        """Overwrite the live window; leave every result in scrollback on the final draw."""
        terminal = shutil.get_terminal_size()
        columns, height = terminal.columns - 1, terminal.lines - 1
        with self.board.lock:
            self.board.fit(columns)
            lines = self.board.lines(int(time.monotonic() * FPS), None if final else height)
        if not final:
            lines = lines[:height]  # Even a mid-run resize below the minimum cannot scroll a frame.
        # A synchronized update (mode 2026): the terminal shows the frame whole, never half redrawn.
        out = ["\x1b[?2026h"]
        if self.height:
            out.append(f"\r\x1b[{self.height}A")
        out += [f"\x1b[2K{clip(line, columns)}\n" for line in lines]
        out.append("\x1b[J\x1b[?2026l")
        self.height = len(lines)
        sys.stdout.write("".join(out))
        sys.stdout.flush()


def emit(lines: list[str]) -> None:
    """Print ``lines`` and flush, so piped output arrives row by row."""
    print("\n".join(lines), flush=True)


def clip(line: str, columns: int) -> str:
    """``line`` cut to ``columns`` visible characters; colour codes are kept and take no room."""
    kept, room = [], columns
    for part in SGR.split(line):
        if SGR.fullmatch(part):
            kept.append(part)
        elif room > 0:
            kept.append(part[:room])
            room -= len(part)
    return "".join(kept)


def reference_version(name: str) -> str:
    """``CPython 3.15.2``, ``node v26.2.0`` or ``bun 1.4.4``; dies when the JavaScript runtime is
    needed but not on PATH."""
    if name == "cpython":
        return f"CPython {oracle.pin()}"
    executable = RUNTIMES[name].executable
    if executable is None:
        oracle.die(f"JavaScript and TypeScript programs are checked and timed against {name}, which is not on PATH")
    found = subprocess.run([executable, "--version"], capture_output=True, text=True, check=False)
    return f"{name} {found.stdout.strip()}"




def duration(ns: int) -> str:
    """Choose a unit that preserves sub-millisecond samples and exact clock zeros."""
    if ns < 1_000:
        return f"{ns} ns"
    if ns < 1_000_000:
        return f"{ns / 1_000:.1f} µs"
    if ns < 1_000_000_000:
        return f"{ns / 1_000_000:.1f} ms"
    return f"{ns / 1_000_000_000:.2f} s"


def times(ratio: float) -> str:
    """``×1.23``, ``×12.3`` or ``×123``: three significant digits in six columns."""
    return f"×{ratio:.2f}" if ratio < 9.995 else f"×{ratio:.1f}" if ratio < 99.95 else f"×{ratio:.0f}"


def tone(ratio: float) -> int:
    """Green when x2 is at least 5% faster, red when at least 5% slower, yellow in between."""
    return GREEN if ratio >= 1.05 else RED if ratio <= 0.95 else YELLOW


def clock(seconds: float) -> str:
    """Elapsed time as ``42s`` or ``3m07s``."""
    minutes, seconds = divmod(int(seconds), 60)
    return f"{minutes}m{seconds:02d}s" if minutes else f"{seconds}s"


def local_program(path: Path) -> Program:
    """The row of the snippet, kernel or program at ``path``: a cold-start row for a Python file
    named ``import_*``."""
    cold = path.name.startswith(COLD_PREFIX) and path.suffix == ".py"
    return Program(path.stem, path, cold_start=cold)


def local_programs(names: list[str], langs: list[str]) -> list[Program]:
    """Programs named as snippets, kernels or paths; when none are, every snippet of ``langs`` in
    ``bench/micro/`` except ``NOT_DEFAULT``.

    A path runs in the language of its suffix. Any other name finds a snippet or kernel in each of
    ``langs`` that has one, or only in its own language when it ends in that language's suffix.
    """
    selected = []
    if not names:
        for lang in langs:
            suffix = LANGS[lang][0]
            found = sorted(path for path in MICRO.glob(f"*{suffix}") if path.stem not in NOT_DEFAULT)
            if not found:
                oracle.die(f"{oracle.rel(MICRO)} has no {suffix} snippets")
            selected += [local_program(path) for path in found]
        return selected
    for name in names:
        path = next((path for path in (Path(name), oracle.ROOT / name) if path.is_file()), None)
        if path is not None:
            selected.append(local_program(path.resolve()))
            continue
        own = [lang for lang, suffixes in LANGS.items() if name.endswith(suffixes[0])]
        found = []
        for suffix in (LANGS[lang][0] for lang in own or langs):
            stem = name.removesuffix(suffix)
            candidates = (MICRO / f"{stem}{suffix}", bench.BENCH / f"{stem}{suffix}")
            found += [path for path in candidates if path.is_file()][:1]
        if not found:
            oracle.die(f"no {' or '.join(own or langs)} snippet, kernel or file named {name}")
        selected += [local_program(path) for path in found]
    return selected


def measure_row(board: Board, row: Row, workers: dict[tuple[int, str], Worker | WorkerError], timeout: float) -> None:
    """Check and sample one program using the session workers."""
    program = row.program
    try:
        source = program.path.read_bytes()
    except OSError as error:
        with board.lock:
            board.fail(row, 0, "source", f"{program.name}: {error}")
            for i, cell in enumerate(row.cells[1:], 1):
                if board.applies(program.lang, i):
                    cell.error = "skipped"
        return None
    expected: bytes | None = None
    for lap in range(1 + board.runs):
        for column, impl in enumerate(board.impls):
            cell = row.cells[column]
            if cell.error or not board.applies(program.lang, column):
                continue
            checker = reference(program.lang, board.js)
            who = checker if impl.is_oracle else impl.label
            if column < board.first_x2 and board.oracle_modes[column] and program.lang != "py":
                who += f" {RUNTIMES[checker].jitless}"
            with board.lock:
                row.active = column
            try:
                key = (column, checker if impl.is_oracle else "x2")
                worker = workers[key]
                if isinstance(worker, WorkerError):
                    raise worker
                try:
                    got = worker.sample(program, source, timeout)
                except (WorkerError, OSError):
                    if not (program.fresh_worker or program.cold_start):
                        del workers[key]
                    raise
            except (WorkerError, OSError) as error:
                short = error.short if isinstance(error, WorkerError) else "worker"
                with board.lock:
                    board.fail(row, column, short, f"{program.name} [{who}]: {error}")
            else:
                with board.lock:
                    if expected is None:
                        expected = got.stdout
                    if got.stdout != expected:
                        board.fail(row, column, "differs", f"{program.name} [{who}]: "
                                   f"printed {got.stdout[:200]!r}, expected {expected[:200]!r}")
                    elif lap or not board.runs:
                        cell.record(got)
            if expected is None:  # Without a successful oracle check no sample can be validated.
                with board.lock:
                    for i, other in enumerate(row.cells[1:], 1):
                        if board.applies(program.lang, i):
                            other.error = "skipped"
                return None
        with board.lock:
            row.checked = True
    return None


def run(board: Board, display: Display, timeout: float) -> None:
    """Reuse interpreter workers across rows, replacing any that failed during sampling."""
    workers: dict[tuple[int, str], Worker | WorkerError] = {}
    with ExitStack() as stack:
        for row in board.rows:
            for column, impl in enumerate(board.impls):
                if not board.applies(row.program.lang, column):
                    continue
                key = (column, reference(row.program.lang, board.js) if impl.is_oracle else "x2")
                if key in workers:
                    continue
                try:
                    worker = Worker(impl, row.program, board.metric, js=board.js,
                                    jitless=impl.is_oracle and board.oracle_modes[column]
                                    and row.program.lang != "py")
                    workers[key] = stack.enter_context(worker)
                except (WorkerError, OSError) as error:
                    workers[key] = (error if isinstance(error, WorkerError)
                                    else WorkerError("worker error", str(error)))
            measure_row(board, row, workers, timeout)
            with board.lock:
                row.active, row.done = None, True
            display.finished(row)


def measure_table(impls: list[bench.Impl], programs: list[Program], runs: int, metric: str,
                  timeout: float, js: str = "node") -> Board:
    """Measure ``programs`` under ``impls`` (oracle first) by ``metric`` (``instructions``, ``cpu`` or
    ``wall``) over ``runs`` runs after each check (0: the check run is measured) while drawing the
    table, JavaScript and TypeScript against the ``js`` runtime; returns the finished board.
    ``plb_standing.py`` reuses it for its harness ratios."""
    x2 = Path(next(impl.cmd[0] for impl in impls if not impl.is_oracle))
    tty = sys.stdout.isatty()
    terminal = shutil.get_terminal_size()
    oracle_modes = (False,)
    if any(program.lang != "py" for program in programs):
        oracle_modes = tuple(sorted({impl.interpreter_only for impl in impls if not impl.is_oracle}))
    columns = [*[impls[0]] * len(oracle_modes), *(impl for impl in impls if not impl.is_oracle)]
    rows = [Row(program, [Cell() for _ in columns]) for program in programs]
    board = Board(columns, oracle_modes, rows, max(0, runs), metric, x2, js,
                  Style(tty and "NO_COLOR" not in os.environ))
    if tty:
        board.fit(terminal.columns - 1)
    live = tty and board.width() < terminal.columns and len(board.lines(0, terminal.lines - 1)) < terminal.lines
    with Display(board, live) as display:
        run(board, display, timeout)
    return board


def add_program_arguments(parser: argparse.ArgumentParser) -> None:
    """The program selection options ``selected_programs`` reads: names or paths, ``--lang``, and
    ``--plb`` or ``--ben`` with its ``--scale``."""
    parser.add_argument("programs", nargs="*",
                        help="snippet names, kernel names or paths; with --plb, upstream problems or "
                             "variants; with --ben, structures or structure/case")
    parser.add_argument("--lang", default="py",
                        help=f"comma list of languages to run, from {', '.join(LANGS)} (default py); "
                             "js and ts are compared with a JavaScript runtime, node by default")
    suites = parser.add_mutually_exclusive_group()
    suites.add_argument("--plb", action="store_true",
                        help="run the pinned Programming Language Benchmarks suites instead of local snippets")
    suites.add_argument("--ben", action="store_true",
                        help="run the pinned ben-chmarks.com data structure suite (Python) instead of local snippets")
    parser.add_argument("--scale", type=float, default=1.0,
                        help="--ben entry counts as a multiple of the published ones (default 1)")


def selected_programs(parser: argparse.ArgumentParser, args: argparse.Namespace) -> list[Program]:
    """The programs the ``add_program_arguments`` options select, grouped by language in ``--lang``
    order and named with their language's suffix when several languages appear. A malformed
    ``--lang`` is a ``parser`` error."""
    langs = list(dict.fromkeys(lang.strip() for lang in args.lang.split(",") if lang.strip()))
    if not langs or any(lang not in LANGS for lang in langs):
        parser.error(f"--lang wants a comma list of {', '.join(LANGS)}, got {args.lang!r}")
    if not math.isfinite(args.scale) or args.scale <= 0:
        parser.error("--scale must be positive and finite")
    if args.scale != 1 and not args.ben:
        parser.error("--scale applies to --ben only")
    if args.plb:
        import micro_plb
        programs = micro_plb.programs(args.programs, langs)
    elif args.ben:
        import micro_ben
        programs = micro_ben.programs(args.programs, langs, args.scale)
    else:
        programs = local_programs(args.programs, langs)
    order = [*langs, *LANGS]
    programs.sort(key=lambda program: order.index(program.lang))
    if len({program.lang for program in programs}) > 1:
        programs = [replace(program, name=f"{program.name}.{program.lang}") for program in programs]
    return programs


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Live table of x2 against CPython and node or bun on micro-benchmarks.")
    add_program_arguments(parser)
    parser.add_argument("--js", choices=tuple(RUNTIMES), default="node",
                        help="runtime that checks and times js and ts programs (default node)")
    parser.add_argument("--impls", default="oracle,static,turbo",
                        help=f"comma list of {', '.join(bench.IMPLS)}; oracle and one x2 at least")
    parser.add_argument("--x2", default="target/release/x2")
    rounds = parser.add_mutually_exclusive_group()
    rounds.add_argument("--runs", type=int,
                        help="measured runs per implementation after the check (the least cost is kept; "
                             "default 1 counting instructions, 7 timing, 2 with --ben)")
    rounds.add_argument("--fast", action="store_true",
                        help="quicker, less precise: counting instructions, the check run is the measured "
                             "one (cold); timing, one timed run after the check, as --runs=1")
    parser.add_argument("--metric", choices=("instructions", "cpu", "wall"),
                        help="instructions: retired by the worker process (default but for --plb); "
                             "cpu: CPU time of the worker and its reaped children (default for --plb); "
                             "wall: elapsed time")
    parser.add_argument("--timeout", type=float, default=120.0, help="seconds allowed per run")
    args = parser.parse_args()
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("--timeout must be positive and finite")
    metric = args.metric or ("cpu" if args.plb else "instructions")
    if metric == "instructions":
        if reason := counters.unavailable():
            oracle.die(f"{reason}; pass --metric=cpu to measure CPU time instead")
        runs = 0 if args.fast else 1 if args.runs is None else max(1, args.runs)
    else:
        runs = 1 if args.fast else args.runs
        if runs is None:
            runs = 2 if args.ben else 7
        runs = max(1, runs)
    programs = selected_programs(parser, args)
    if metric == "instructions" and (forking := [p.name for p in programs if p.fork_workers]):
        parser.error(f"{', '.join(forking)} fork workers whose instructions the worker's counter "
                     "does not see: use --metric=cpu")
    impls = sorted(bench.make_impls(args.impls, args.x2), key=lambda impl: not impl.is_oracle)
    if not impls[0].is_oracle or impls[-1].is_oracle:
        oracle.die("--impls needs the oracle and at least one x2 implementation: multipliers compare them")
    try:
        board = measure_table(impls, programs, runs, metric, args.timeout, args.js)
    except KeyboardInterrupt:
        return 130
    for problem in board.problems:
        print(f"error: {problem}")
    return 1 if board.problems else 0


if __name__ == "__main__":
    sys.exit(main())
