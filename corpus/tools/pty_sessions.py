"""Terminal sessions under a pseudo-terminal: x2 against the pinned CPython, byte for byte.

Usage: pty_sessions.py [--x2 PATH] [--list] [NAME ...]

Each scenario starts the interpreter on a fresh 24x80 pseudo-terminal (``TERM=xterm-256color``,
a fresh empty ``HOME``, optionally a seeded ``~/.python_history``), types its keys with a pause
after each, and records everything the terminal received plus the history file left behind.
The interactive banner (its first line names the build) is dropped before comparing. A scenario
passes when x2's transcript and history file equal the oracle's. Covers the basic REPL over
``readline`` (editing, history recall and persistence, completion, Ctrl-C, Ctrl-D),
``input()`` over ``readline``, the default ``_pyrepl`` REPL's history, and full-screen
``curses``/``curses.panel`` programs. Exit status 1 when any scenario differs.
"""

import argparse
import fcntl
import os
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field

import oracle

CURSES_PROGRAM = """\
import curses, curses.panel
def main(stdscr):
    curses.start_color()
    curses.init_pair(1, curses.COLOR_RED, curses.COLOR_BLACK)
    stdscr.addstr(0, 0, "Hello curses", curses.A_BOLD)
    stdscr.addstr(1, 0, "colour", curses.color_pair(1))
    stdscr.addstr(2, 0, "\\u00fcn\\u00efc\\u00f6d\\u00e9 \\u2713")
    win = curses.newwin(5, 20, 4, 4)
    win.box()
    win.addstr(1, 1, "in a box")
    top = curses.newwin(3, 10, 6, 10)
    top.bkgd("#")
    lower, upper = curses.panel.new_panel(win), curses.panel.new_panel(top)
    curses.panel.update_panels()
    curses.doupdate()
    stdscr.keypad(True)
    keys = [stdscr.getch() for _ in range(3)]
    lower.top()
    curses.panel.update_panels()
    stdscr.addstr(12, 0, repr(keys))
    stdscr.refresh()
    wide = stdscr.get_wch()
    return keys, wide, stdscr.getyx(), stdscr.getmaxyx(), stdscr.instr(0, 0, 12), upper.below() is lower
print(curses.wrapper(main))
"""

CURSES_INPUT_PROGRAM = """\
import curses
def main(stdscr):
    curses.noecho()
    curses.cbreak()
    win = curses.newwin(3, 30, 2, 2)
    win.keypad(True)
    win.addstr(0, 0, "type: ")
    curses.echo()
    text = win.getstr(0, 6, 10)
    curses.noecho()
    win.erase()
    win.addstr(1, 0, text)
    win.refresh()
    stdscr.scrollok(True)
    stdscr.setscrreg(10, 14)
    for line in range(8):
        stdscr.addstr(14, 0, "line %d" % line)
        stdscr.scroll()
    stdscr.refresh()
    return text, win.getch(), curses.has_colors(), curses.LINES, curses.COLS
print(curses.wrapper(main))
"""


@dataclass
class Scenario:
    """One terminal session: interpreter arguments, environment additions, keys typed."""

    name: str
    args: list[str]
    keys: list[bytes]
    env: dict[str, str] = field(default_factory=dict)
    history: bytes | None = None
    pause: float = 0.3


SCENARIOS = [
    Scenario(
        "basic-edit-history",
        [],
        [b"y = 5\r", b"y\x01\x05 + 1\r", b"\x1b[A\r", b"exit()\r"],
        {"PYTHON_BASIC_REPL": "1"},
    ),
    Scenario(
        "basic-seeded-history",
        [],
        [b"\x1b[A\x1b[A\r", b"\x1b[A\r", b"quit()\r"],
        {"PYTHON_BASIC_REPL": "1"},
        b"_HiStOrY_V2_\nprint('one')\nprint(2\\040+\\0402)\n",
    ),
    Scenario(
        "basic-completion",
        [],
        [b"impo\t", b"\t sys\r", b"sys.versio\t\t", b"\x15", b"exit()\r"],
        {"PYTHON_BASIC_REPL": "1"},
    ),
    Scenario(
        "basic-multiline",
        [],
        [b"def f(x):\r", b"    return x * 2\r", b"\r", b"f(21)\r", b"exit()\r"],
        {"PYTHON_BASIC_REPL": "1"},
    ),
    Scenario(
        "basic-interrupt-eof",
        [],
        [b"partial line", b"\x03", b"1 + 1\r", b"\x04"],
        {"PYTHON_BASIC_REPL": "1"},
    ),
    Scenario("dumb-terminal", [], [b"40 + 2\r", b"\x1b[A\r", b"exit()\r"], {"TERM": "dumb"}),
    Scenario("pyrepl-history", [], [b"z = 3\r", b"z * 2\r", b"exit()\r"]),
    Scenario(
        "input-readline",
        ["-c", "import readline; readline.add_history('from history'); "
               "print(repr(input('> '))); print(repr(input('>> ')))"],
        [b"\x1b[A\r", b"abc\x02\x02X\r"],
    ),
    Scenario(
        "input-eof",
        ["-c", "import readline\ntry:\n    input('? ')\nexcept EOFError as e:\n    print('EOF', repr(e))"],
        [b"\x04"],
    ),
    Scenario(
        "input-interrupt",
        ["-c", "import readline\ntry:\n    input('? ')\nexcept KeyboardInterrupt as e:\n    print('KI', repr(e))"],
        [b"abc", b"\x03"],
    ),
    Scenario("curses-panels", ["-c", CURSES_PROGRAM], [b"a", b"\x1bOA", b"q", "é".encode()]),
    Scenario("curses-input", ["-c", CURSES_INPUT_PROGRAM], [b"hello\r", b"x"]),
]


def run(exe: str, scenario: Scenario) -> tuple[bytes, bytes | None]:
    """The terminal transcript of `scenario` under `exe` and the history file it left."""
    home = tempfile.mkdtemp(prefix="pty-session-")
    history = os.path.join(home, ".python_history")
    try:
        if scenario.history is not None:
            with open(history, "wb") as stream:
                stream.write(scenario.history)
        env = oracle.child_env()
        env.pop("PYTHONNOUSERSITE", None)
        env.update(TERM="xterm-256color", HOME=home, LANG="en_US.UTF-8", LC_ALL="",
                   LC_CTYPE="en_US.UTF-8")
        env.update(scenario.env)
        master, slave = os.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        process = subprocess.Popen(
            [exe, *scenario.args], stdin=slave, stdout=slave, stderr=slave, env=env, cwd=home,
            start_new_session=True,
            preexec_fn=lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0),
        )
        os.close(slave)
        output = bytearray()

        def pump(seconds: float) -> bool:
            end = time.monotonic() + seconds
            while time.monotonic() < end:
                ready, _, _ = select.select([master], [], [], 0.05)
                if ready:
                    try:
                        data = os.read(master, 65536)
                    except OSError:
                        return False
                    if not data:
                        return False
                    output.extend(data)
            return True

        alive = pump(1.5)
        for key in scenario.keys:
            if not alive:
                break
            os.write(master, key)
            alive = pump(scenario.pause)
        if alive:
            pump(1.0)
        if process.poll() is None:
            process.kill()
        process.wait()
        os.close(master)
        saved = None
        if os.path.exists(history):
            with open(history, "rb") as stream:
                saved = stream.read()
        return bytes(output), saved
    finally:
        shutil.rmtree(home, ignore_errors=True)


def normalise(transcript: bytes) -> bytes:
    """`transcript` without the interactive banner's first line."""
    if transcript.startswith(b"Python 3."):
        return transcript.split(b"\r\n", 1)[-1]
    return transcript


def main() -> int:
    oracle.ensure()
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--x2", default=str(oracle.ROOT / "target/release/x2"))
    parser.add_argument("--list", action="store_true", help="list scenario names")
    parser.add_argument("names", nargs="*")
    args = parser.parse_args()
    if args.list:
        print("\n".join(scenario.name for scenario in SCENARIOS))
        return 0
    chosen = [scenario for scenario in SCENARIOS if not args.names or scenario.name in args.names]
    x2 = os.path.abspath(args.x2)
    jobs = [(exe, scenario) for scenario in chosen for exe in (sys.executable, x2)]
    with ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(lambda job: run(*job), jobs))
    failed = 0
    for index, scenario in enumerate(chosen):
        (cpython, cpython_history), (x2, x2_history) = results[2 * index], results[2 * index + 1]
        same = normalise(cpython) == normalise(x2) and cpython_history == x2_history
        failed += not same
        print(f"{'ok  ' if same else 'DIFF'} {scenario.name}")
        if not same:
            print(f"  cpython: {normalise(cpython)!r}\n  history: {cpython_history!r}")
            print(f"  x2:     {normalise(x2)!r}\n  history: {x2_history!r}")
    print(f"pty_sessions: {len(chosen) - failed}/{len(chosen)} scenarios identical")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
