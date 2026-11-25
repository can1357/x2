# x2-only: _x2.interrupt ends C code blocked in a system call with the GIL released (ADR 0209)
# modules: t_subinterp_interrupt
import os
import signal
import sys
import threading
import time

import _x2
import concurrent.interpreters as ci

path = sys.argv[1]
sys.path.insert(0, path)

import t_subinterp_interrupt as m

# Nothing pending: both checks are quiet, in main and in a subinterpreter.
assert m.quiet_checks() == 0
assert signal.getsignal(signal.SIGURG) == signal.SIG_DFL

# x2's own SIGURGs never reach a Python handler.
urgent = []
assert signal.signal(signal.SIGURG, lambda number, frame: urgent.append(number)) == signal.SIG_DFL

interp = ci.create()
interp.exec(f"""
import sys
sys.path.insert(0, {path!r})
import t_subinterp_interrupt as m
assert m.quiet_checks() == 0
""")


def check(function):
    r, w = os.pipe()
    ready = ci.create_queue()
    interp.prepare_main(ready=ready, r=r)
    outcome = []

    def runner():
        try:
            interp.exec(f"ready.put('go')\nm.{function}(r)")
            outcome.append(None)
        except ci.ExecutionFailed as exc:
            outcome.append(exc.excinfo.type.__name__)

    before = m.eintrs()
    thread = threading.Thread(target=runner)
    thread.start()
    assert ready.get(timeout=5.0) == "go"
    time.sleep(0.05)
    start = time.monotonic()
    assert _x2.interrupt(interp.id) is True
    thread.join(timeout=5.0)
    elapsed = (time.monotonic() - start) * 1000.0
    assert not thread.is_alive(), function
    os.close(r)
    os.close(w)
    assert outcome == ["KeyboardInterrupt"], (function, outcome)
    assert elapsed < 200.0, f"{function}: {elapsed:.1f} ms"
    assert m.eintrs() > before, function
    assert _x2.interrupt(interp.id) is False

    # The subinterpreter runs the next exec normally, the same read included.
    r, w = os.pipe()
    os.write(w, b"x")
    interp.prepare_main(r=r)
    interp.exec(f"assert m.{function}(r) == b'x'\nassert m.quiet_checks() == 0")
    os.close(r)
    os.close(w)


check("blocking_read")
check("blocking_read_occurred")
interp.close()

time.sleep(0.1)
assert urgent == [], urgent

# A real SIGURG still runs the Python handler; SIG_DFL ignores it again.
os.kill(os.getpid(), signal.SIGURG)
deadline = time.monotonic() + 5.0
while not urgent and time.monotonic() < deadline:
    time.sleep(0.01)
assert urgent == [signal.SIGURG], urgent
assert signal.getsignal(signal.SIGURG) is not signal.SIG_DFL
signal.signal(signal.SIGURG, signal.SIG_DFL)
assert signal.getsignal(signal.SIGURG) == signal.SIG_DFL
os.kill(os.getpid(), signal.SIGURG)
time.sleep(0.05)
assert urgent == [signal.SIGURG], urgent
print("ok")
