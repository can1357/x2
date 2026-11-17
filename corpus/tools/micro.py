"""Live table of micro-benchmarks: x2 against the pinned CPython, filled in as results arrive.

Usage: micro.py [NAME|PATH ...] [--impls oracle,match,threaded] [--x2 PATH] [--runs N]
                [--metric cpu|wall] [--timeout S] [--min-net MS]

NAME is a snippet in ``bench/micro/`` (``call`` for ``bench/micro/call.py``) or a kernel in
``bench/``; PATH is any program. Default: every snippet in ``bench/micro/``.

Every program first runs once per implementation, and x2 must print exactly the oracle's
stdout with exit status 0. Then every implementation runs ``--runs`` times, interleaved, and
the best time is kept; every timed run must again exit 0 with the oracle's stdout or its cell
fails. When the x2 binary changes on disk (mtime, inode or size) during the run, timing
stops and the change is reported. An empty program measured first, and again right after
every timed run of every program under the same implementation, gives each implementation's
start-up cost: the best of all those runs, so load early in the session cannot inflate it. It is
subtracted before the multiplier ``×`` = CPython time ÷ x2 time is computed (above 1: x2 is
faster). How far the median start-up run lands above the best one, or ``--min-net`` if larger,
is the floor: a program whose best time is within it of the best start-up is shown as ``<floor``
with a lower-bound multiplier ``>×``, and is left out of the geometric mean, which the footer
says. The default metric is CPU time (user + system), which other load on the machine disturbs far less
than wall time.

On a terminal the table redraws in place; elsewhere, or when it does not fit, each row is
printed when it finishes. Nothing is appended to ``bench/history.jsonl``: gates and status
reports use ``bench.py``.
"""

import argparse
import math
import os
import re
import shutil
import statistics
import sys
import tempfile
import threading
import time
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path

import bench
import oracle

MICRO = bench.BENCH / "micro"
SPINNER = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
FPS = 12
TIME_WIDTH = 11
RATIO_WIDTH = 6
PROGRESS_WIDTH = 7
# The multiplier bar: HALF cells each side of the 1× mark, full at 2**OCTAVES either way.
HALF = 10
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

    samples: list[float] = field(default_factory=list)
    error: str | None = None

    @property
    def best(self) -> float:
        return min(self.samples, default=math.inf)

    @property
    def runs(self) -> int:
        return len(self.samples)


@dataclass
class Row:
    """One program across every implementation; ``cells`` follow ``Board.impls``."""

    name: str
    path: Path
    cells: list[Cell]
    active: int | None = None
    checked: bool = False
    done: bool = False


@dataclass
class Board:
    """What the table shows. The runner updates it and the display draws it, both under ``lock``.

    ``impls[0]`` is the oracle and ``rows[0]`` the empty program that measures start-up.
    """

    impls: list[bench.Impl]
    rows: list[Row]
    runs: int
    metric: str
    x2: Path
    style: Style
    min_net: float = 0.0
    bars: bool = True
    problems: list[str] = field(default_factory=list)
    started: float = field(default_factory=time.monotonic)
    lock: threading.Lock = field(default_factory=threading.Lock)

    def fail(self, row: Row, column: int, short: str, problem: str) -> None:
        """Mark a cell failed with ``short`` and report ``problem`` after the table."""
        row.cells[column].error = short
        self.problems.append(problem)

    def net(self, row: Row, column: int) -> float | None:
        """Best time of ``row`` under ``impls[column]`` minus that implementation's start-up, at least its noise floor."""
        cell, start = row.cells[column], self.rows[0].cells[column]
        if cell.error or not cell.runs:
            return None
        if row is self.rows[0]:
            return cell.best
        if start.error or not start.runs:
            return None
        return max(self.floor(column), cell.best - start.best)

    def floor(self, column: int) -> float:
        """Floor of net times under ``impls[column]``: the median start-up run's excess over the best one, or ``min_net``.

        A program within this of start-up ran too briefly to measure; :meth:`net` reports the floor instead.
        """
        samples = self.rows[0].cells[column].samples
        return max(self.min_net, statistics.median(samples) - min(samples) if samples else 0.0)

    def unresolved(self, row: Row, column: int) -> bool:
        """Whether ``row``'s net time under ``impls[column]`` is the noise floor: an upper bound, not a measurement."""
        return row is not self.rows[0] and self.net(row, column) == self.floor(column)

    def ratio(self, row: Row, column: int) -> float | None:
        """CPython's net time over ``impls[column]``'s: above 1 when x2 is faster.

        A lower bound when x2's time is :meth:`unresolved`; None when CPython's is, or either is missing.
        """
        base, mine = self.net(row, 0), self.net(row, column)
        return base / mine if base and mine and not self.unresolved(row, 0) else None

    @property
    def name_width(self) -> int:
        """Width of the first column: the longest program name or title."""
        return max(len("program"), len("geomean"), *(len(row.name) for row in self.rows))

    def widths(self) -> list[int]:
        """Content width of every column: name, CPython, one per x2 implementation, progress."""
        x2 = TIME_WIDTH + 1 + RATIO_WIDTH + (2 + 2 * HALF if self.bars else 0)
        return [self.name_width, TIME_WIDTH, *[x2] * (len(self.impls) - 1), PROGRESS_WIDTH]

    def width(self) -> int:
        """Visible width of a table line."""
        widths = self.widths()
        return sum(widths) + 3 * len(widths) + 1

    def rule(self, left: str, middle: str, right: str) -> str:
        """A horizontal border drawn with the given corner and junction characters."""
        return self.style(left + middle.join("─" * (width + 2) for width in self.widths()) + right, DIM)

    def join(self, cells: list[str]) -> str:
        """One table line from padded cell contents."""
        bar = self.style("│", DIM)
        return bar + bar.join(f" {cell} " for cell in cells) + bar

    def head(self) -> list[str]:
        """Title, legend, top border, column titles and the rule below them."""
        s = self.style
        built = datetime.fromtimestamp(self.x2.stat().st_mtime)
        when = built.strftime("%H:%M" if built.date() == datetime.now().date() else "%Y-%m-%d %H:%M")
        metric = "CPU time (user + system)" if self.metric == "cpu" else "wall time"
        title = s(f" x2 vs CPython {oracle.pin()}", BOLD) + s(
            f" · {oracle.rel(self.x2)} built {when} · {metric}, best of {self.runs}, start-up subtracted", DIM)
        legend = s(" × = CPython time ÷ x2 time: above 1 x2 is faster · <time and >× = within the floor of start-up (excluded from geomean)", DIM)
        header = [s("program".ljust(self.name_width), BOLD), s("cpython".rjust(TIME_WIDTH), BOLD)]
        for impl in self.impls[1:]:
            text = s(label(impl).rjust(TIME_WIDTH + 1 + RATIO_WIDTH), BOLD)
            if self.bars:
                text += " " + s(f"{'slower ':>{HALF}}┊{' faster':<{HALF}}", DIM)
            header.append(text)
        header.append(s("runs".ljust(PROGRESS_WIDTH), BOLD))
        return [title, legend, self.rule("┌", "┬", "┐"), self.join(header), self.rule("├", "┼", "┤")]

    def row_lines(self, index: int, frame: int) -> list[str]:
        """The line of ``rows[index]``, plus the rule that sets the start-up row apart."""
        line = self.row_line(self.rows[index], frame)
        return [line, self.rule("├", "┼", "┤")] if index == 0 else [line]

    def row_line(self, row: Row, frame: int) -> str:
        """The table line of ``row``; ``frame`` animates the spinner."""
        s = self.style
        cells = [s(row.name.ljust(self.name_width), *((DIM,) if row is self.rows[0] else ())),
                 self.time_cell(row, 0, frame)]
        for column in range(1, len(self.impls)):
            ratio = self.ratio(row, column)
            bound = self.unresolved(row, column)
            cells.append(self.time_cell(row, column, frame) + " " + self.multiplier(ratio, row.done, bound))
        cells.append(self.progress(row))
        return self.join(cells)

    def time_cell(self, row: Row, column: int, frame: int) -> str:
        """Net time of a cell: a spinner while it runs, ``·`` before, ``✗`` and a reason on failure."""
        s, cell = self.style, row.cells[column]
        if cell.error:
            return s(f"✗ {cell.error}"[:TIME_WIDTH].rjust(TIME_WIDTH), RED)
        net = self.net(row, column)
        shown = ("<" if self.unresolved(row, column) else "") + duration(cell.best if net is None else net)
        if row.active == column:
            text = shown if cell.runs else "" if row.checked else "check"
            return s(SPINNER[frame % len(SPINNER)], CYAN) + s(text.rjust(TIME_WIDTH - 1), DIM)
        if not cell.runs:
            return s("·".rjust(TIME_WIDTH), DIM)
        text = shown.rjust(TIME_WIDTH)
        return text if row.done else s(text, DIM)

    def multiplier(self, ratio: float | None, final: bool, bound: bool) -> str:
        """The ``×`` figure, prefixed ``>`` when it is a lower ``bound``, and when there is room its bar; dim until final."""
        s = self.style
        weight = BOLD if final else DIM
        sign = ">" if bound else ""
        text = s((sign + times(ratio)).rjust(RATIO_WIDTH), tone(ratio), weight) if ratio else " " * RATIO_WIDTH
        if not self.bars:
            return text
        mark = s("┊", DIM)
        if not ratio:
            return f"{text} {' ' * HALF}{mark}{' ' * HALF}"
        cells = min(2 * HALF, round(abs(math.log2(ratio)) / OCTAVES * 2 * HALF))
        blocks = "█" * (cells // 2)
        codes = (tone(ratio),) if final else (tone(ratio), DIM)
        if ratio >= 1:
            return f"{text} {' ' * HALF}{mark}" + s((blocks + "▌" * (cells % 2)).ljust(HALF), *codes)
        return f"{text} " + s(("▐" * (cells % 2) + blocks).rjust(HALF), *codes) + mark + " " * HALF

    def progress(self, row: Row) -> str:
        s = self.style
        if row.done:
            failed = any(cell.error for cell in row.cells)
            return s(("✗" if failed else "✓").ljust(PROGRESS_WIDTH), RED if failed else GREEN)
        if row.active is None:
            return s("·".ljust(PROGRESS_WIDTH), DIM)
        if not row.checked:
            return s("check".ljust(PROGRESS_WIDTH), CYAN)
        runs = min((cell.runs for cell in row.cells if not cell.error), default=0)
        filled = round(runs / self.runs * PROGRESS_WIDTH)
        return s("▰" * filled, CYAN) + s("▱" * (PROGRESS_WIDTH - filled), DIM)

    def foot(self) -> list[str]:
        """Geometric means over the finished programs, the bottom border and the status line."""
        s = self.style
        finished = [row for row in self.rows[1:] if row.done]
        cells = [s("geomean".ljust(self.name_width), BOLD), " " * TIME_WIDTH]
        floored = []
        for column in range(1, len(self.impls)):
            ratios = [self.ratio(row, column) for row in finished if not self.unresolved(row, column)]
            ratios = [ratio for ratio in ratios if ratio]
            mean = bench.geomean(ratios) if ratios else None
            low = [row.name for row in finished if self.ratio(row, column) and self.unresolved(row, column)]
            if low:
                floored.append(f"{label(self.impls[column])}: {len(low)} ({', '.join(low)})")
            cells.append(s(f"n={len(ratios)}".rjust(TIME_WIDTH), DIM) + " " + self.multiplier(mean, True, False))
        cells.append(" " * PROGRESS_WIDTH)
        lines = [self.rule("├", "┼", "┤"), self.join(cells), self.rule("└", "┴", "┘"), self.status(len(finished))]
        if floored:
            lines.append(s(" geomean over resolved rows only; rows at the floor, excluded: " + "; ".join(floored),
                           YELLOW))
        return lines

    def status(self, finished: int) -> str:
        """Progress, elapsed time and machine load, with a warning when the machine is busy."""
        s = self.style
        load, cpus = os.getloadavg()[0], os.cpu_count() or 1
        text = s(f" {finished}/{len(self.rows) - 1} programs · {clock(time.monotonic() - self.started)}"
                 f" · load {load:.1f} on {cpus} CPUs", DIM)
        if load > cpus / 2:
            advice = ("CPU time keeps the multipliers steady" if self.metric == "cpu"
                      else "wall times are inflated; --metric=cpu is steadier")
            text += s(f"  busy machine: {advice}", YELLOW)
        return text

    def lines(self, frame: int) -> list[str]:
        """The whole table."""
        body = [line for index in range(len(self.rows)) for line in self.row_lines(index, frame)]
        return self.head() + body + self.foot()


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
            self.draw()
            sys.stdout.write("\x1b[?25h")
            sys.stdout.flush()
        else:
            emit(self.board.foot())

    def finished(self, index: int) -> None:
        """Row ``index`` is complete: print it, unless the live table already shows it."""
        if not self.live:
            emit(self.board.row_lines(index, 0))

    def refresh(self) -> None:
        """Redraw loop of the live display's thread."""
        while not self.stop.wait(1 / FPS):
            self.draw()

    def draw(self) -> None:
        """Overwrite the previously drawn table with the current one."""
        with self.board.lock:
            lines = self.board.lines(int(time.monotonic() * FPS))
        # A line longer than the terminal would wrap and break the cursor arithmetic.
        columns = shutil.get_terminal_size().columns - 1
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


def label(impl: bench.Impl) -> str:
    """Column title: ``cpython``, ``x2``, ``x2 match`` or ``x2 threaded``."""
    if impl.is_oracle:
        return impl.label
    return " ".join(["x2", *(flag.removeprefix("--driver=") for flag in impl.flags)])


def duration(seconds: float) -> str:
    """``12.3 ms`` below ten seconds, ``12.34 s`` above."""
    return f"{seconds * 1000:.1f} ms" if seconds < 10 else f"{seconds:.2f} s"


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


def programs(names: list[str]) -> list[Path]:
    """Programs named as snippets, kernels or paths; every snippet in ``bench/micro/`` when none are."""
    if not names:
        found = sorted(MICRO.glob("*.py"))
        if not found:
            oracle.die(f"{oracle.rel(MICRO)} has no snippets")
        return found
    paths = []
    for name in names:
        stem = name.removesuffix(".py")
        candidates = (Path(name), oracle.ROOT / name, MICRO / f"{stem}.py", bench.BENCH / f"{stem}.py")
        found = next((path for path in candidates if path.is_file()), None)
        if found is None:
            oracle.die(f"no snippet, kernel or file named {name}")
        paths.append(found.resolve())
    return paths


def check(board: Board, row: Row, timeout: float) -> bench.Measurement | None:
    """One untimed run per implementation; x2 must print what the oracle prints. The oracle's run, None if it fails."""
    want = None
    for column, impl in enumerate(board.impls):
        with board.lock:
            row.active = column
        got = bench.measure([*impl.cmd, str(row.path)], timeout)
        with board.lock:
            if want is None:
                if got.exit or got.timed_out:
                    board.fail(row, column, "timeout" if got.timed_out else f"exit {got.exit}",
                               f"{row.name} [cpython]: exit {got.exit}: "
                               + got.stderr.decode(errors="replace").strip()[-300:])
                    for cell in row.cells[1:]:
                        cell.error = "skipped"
                    return None
                want = got
            elif got.timed_out:
                board.fail(row, column, "timeout", f"{row.name} [{impl.label}]: timed out after {timeout:g}s")
            elif got.exit or got.stdout != want.stdout:
                board.fail(row, column, f"exit {got.exit}" if got.exit else "differs",
                           bench.mismatch(row.name, impl, got, want))
    with board.lock:
        row.checked = True
    return want


def run(board: Board, display: Display, timeout: float) -> None:
    """Check, then time, every row in order; the board changes as each result arrives."""
    watch = bench.BinaryWatch(board.impls)
    for index, row in enumerate(board.rows):
        want = check(board, row, timeout)
        for _ in range(board.runs if want else 0):
            for column, impl in enumerate(board.impls):
                cell = row.cells[column]
                if cell.error:
                    continue
                with board.lock:
                    row.active = column
                got = bench.measure([*impl.cmd, str(row.path)], timeout)
                start = bench.measure([*impl.cmd, str(board.rows[0].path)], timeout) if index else None
                swapped = watch.changed()
                with board.lock:
                    if swapped:
                        for rest in board.rows[index:]:
                            for other in rest.cells[1:]:
                                other.error = other.error or "swapped"
                        board.problems.append(swapped)
                        row.active, row.done = None, True
                        display.finished(index)
                        return
                    if got.exit or got.timed_out:
                        board.fail(row, column, "timeout" if got.timed_out else f"exit {got.exit}",
                                   f"{row.name} [{impl.label}]: a timed run exited {got.exit}")
                    elif got.stdout != want.stdout:
                        board.fail(row, column, "differs",
                                   "a timed run: " + bench.mismatch(row.name, impl, got, want))
                    else:
                        cell.samples.append(got.cpu if board.metric == "cpu" else got.seconds)
                    if start and not start.exit and not start.timed_out and not board.rows[0].cells[column].error:
                        board.rows[0].cells[column].samples.append(
                            start.cpu if board.metric == "cpu" else start.seconds)
        with board.lock:
            row.active, row.done = None, True
        display.finished(index)


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Live table of x2 against CPython on micro-benchmarks.")
    parser.add_argument("programs", nargs="*",
                        help="snippet names (bench/micro/), kernel names (bench/) or paths; default: every snippet")
    parser.add_argument("--impls", default="oracle,match,threaded",
                        help=f"comma list of {', '.join(bench.IMPLS)}; oracle and one x2 at least")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--runs", type=int, default=7, help="timed runs per implementation (best is kept)")
    parser.add_argument("--metric", choices=("cpu", "wall"), default="cpu",
                        help="cpu: the child's user + system time, steady under load (default); wall: elapsed time")
    parser.add_argument("--timeout", type=float, default=120.0, help="seconds allowed per run")
    parser.add_argument("--min-net", type=float, default=0.0, metavar="MS",
                        help="raise the floor to MS milliseconds: shorter net times count as unmeasured")
    args = parser.parse_args()

    impls = sorted(bench.make_impls(args.impls, args.x2), key=lambda impl: not impl.is_oracle)
    if not impls[0].is_oracle or len(impls) < 2:
        oracle.die("--impls needs the oracle and at least one x2 implementation: multipliers compare them")
    paths = programs(args.programs)
    x2 = Path(next(impl.cmd[0] for impl in impls if not impl.is_oracle))
    tty = sys.stdout.isatty()
    terminal = shutil.get_terminal_size()
    with tempfile.TemporaryDirectory() as scratch:
        empty = Path(scratch) / "start-up.py"
        empty.write_text("")
        rows = [Row(path.stem, path, [Cell() for _ in impls]) for path in [empty, *paths]]
        board = Board(impls, rows, max(1, args.runs), args.metric, x2,
                      Style(tty and "NO_COLOR" not in os.environ), min_net=args.min_net / 1000)
        board.bars = not tty or board.width() < terminal.columns
        live = tty and len(board.lines(0)) < terminal.lines
        try:
            with Display(board, live) as display:
                run(board, display, args.timeout)
        except KeyboardInterrupt:
            return 130
    for problem in board.problems:
        print(f"error: {problem}")
    return 1 if board.problems else 0


if __name__ == "__main__":
    sys.exit(main())
