#!/usr/bin/env python3
"""tools/timeout.py DURATION COMMAND [ARG...]: timeout(1) that also kills what COMMAND leaves behind.

A test, fixture or server can start processes that outlive it (a server it never closes, a
`child_process` fixture, a worker); `timeout` leaves them running, orphaned, holding ports,
pipes and CPU. Here COMMAND runs in a process group of its own, watched by a keeper process in
a session of its own. When COMMAND exits, when DURATION passes, or when this script ends in any
way (Ctrl+C, SIGTERM, even SIGKILL), the keeper SIGKILLs the whole group, orphans included.
Processes that start a session or process group of their own (Node's `detached: true`) escape.

DURATION is seconds, or a number followed by s, m, h or d; 0 means no limit. The exit status is
COMMAND's (128 + N when signal N ended it), 124 when DURATION passed, 125 on bad usage, 126 when
COMMAND cannot run and 127 when it is not found; 128 + N when signal N interrupted this script.

    tools/timeout.py 20 target/release/x2 run test-http-agent.js
"""
import os
import select
import signal
import subprocess
import sys
import time
import traceback

UNITS = {"s": 1, "m": 60, "h": 3600, "d": 86400}
# The signals that end the script, the keeper killing COMMAND's group first.
STOPS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)


class Interrupted(Exception):
    """A signal that ends the script; the keeper then kills COMMAND's group."""

    def __init__(self, signum: int) -> None:
        super().__init__(signum)
        self.signum = signum


def seconds(text: str) -> float:
    """DURATION in seconds; ``ValueError`` when it is not one."""
    scale = UNITS.get(text[-1:])
    value = float(text[:-1] if scale else text)
    if not value >= 0:
        raise ValueError(text)
    return value * (scale or 1)


def keep(command: list[str], limit: float, watch: int) -> int:
    """Runs COMMAND in a group of its own until it exits, ``limit`` seconds pass (0: no limit)
    or ``watch`` reads end of file (the script is gone), then kills the group; the exit status."""
    # A session of its own: what kills the script's process group misses the keeper.
    os.setsid()
    wake, waker = os.pipe()
    os.set_blocking(waker, False)
    signal.set_wakeup_fd(waker)
    signal.signal(signal.SIGCHLD, lambda _signum, _frame: None)
    try:
        proc = subprocess.Popen(command, process_group=0)
    except OSError as error:
        print(f"timeout.py: cannot run {command[0]}: {error.strerror}", file=sys.stderr, flush=True)
        return 127 if isinstance(error, FileNotFoundError) else 126
    deadline = time.monotonic() + limit if limit else None
    try:
        while (status := proc.poll()) is None:
            left = None if deadline is None else deadline - time.monotonic()
            if left is not None and left <= 0:
                return 124
            ready, _, _ = select.select([watch, wake], [], [], left)
            if watch in ready:
                return 128 + signal.SIGKILL
            if wake in ready:
                os.read(wake, 512)
        return 128 - status if status < 0 else status
    finally:
        # The group outlives its leader while any member runs; an empty group is gone.
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait()


def interrupted(signum: int, _frame: object) -> None:
    raise Interrupted(signum)


def main() -> int:
    try:
        limit = seconds(sys.argv[1])
        command = sys.argv[2:]
        if not command:
            raise IndexError
    except (IndexError, ValueError):
        print(__doc__.split("\n\n")[0], file=sys.stderr)
        return 125
    # The keeper reads end of file on `watch` once the script is gone, however it went.
    watch, held = os.pipe()
    keeper = os.fork()
    if keeper == 0:
        os.close(held)
        try:
            os._exit(keep(command, limit, watch))
        except BaseException:
            traceback.print_exc()
            sys.stderr.flush()
            os._exit(125)
    os.close(watch)
    for signum in STOPS:
        signal.signal(signum, interrupted)
    try:
        _, status = os.waitpid(keeper, 0)
        return os.waitstatus_to_exitcode(status)
    except Interrupted as stop:
        for signum in STOPS:
            signal.signal(signum, signal.SIG_IGN)
        os.close(held)
        os.waitpid(keeper, 0)
        return 128 + stop.signum


if __name__ == "__main__":
    sys.exit(main())
