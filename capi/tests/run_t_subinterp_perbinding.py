# x2-only: per-binding writable static data for NOT_SUPPORTED extensions in non-checking subinterpreters (ADR 0205)
# modules: t_subinterp_perbinding, t_subinterp
import os
import subprocess
import sys
import threading

import _interpreters

path = sys.argv[1]
sys.path.insert(0, path)

# 1. Load in main first (before promotion happens).
import t_subinterp_perbinding as m

assert m.bump() == (1, 110)
assert m.bump() == (2, 120)
main_cached = m.get_cached()
assert type(main_cached) is list
assert main_cached == [0]
main_cached.append("main")
assert m.get_cached() is main_cached
assert m.get_cached() == [0, "main"]

# 2. A checking (isolated) subinterpreter still gets CPython's refusal message.
isolated = _interpreters.create("isolated")
try:
    exc = _interpreters.exec(
        isolated,
        f"""
import sys
sys.path.insert(0, {path!r})
import t_subinterp_perbinding
""",
    )
    assert exc is not None
    assert exc.type.__name__ == "ImportError"
    assert exc.msg == "module t_subinterp_perbinding does not support loading in subinterpreters", exc.msg
finally:
    _interpreters.destroy(isolated)

# 3. Two non-checking subinterpreters: one with legacy config, one via
#    _imp._override_multi_interp_extensions_check(-1).
sub_legacy = _interpreters.create("legacy")
sub_override = _interpreters.create("isolated")

INIT_LEGACY = f"""
import sys
sys.path.insert(0, {path!r})
import t_subinterp_perbinding as m
assert m.interp_id() == {sub_legacy}
assert m.bump() == (1, 110)
c = m.get_cached()
assert type(c) is list
assert c == [{sub_legacy}]
c.append("legacy")
assert m.get_cached() is c
"""

INIT_OVERRIDE = f"""
import _imp, sys
sys.path.insert(0, {path!r})
prev = _imp._override_multi_interp_extensions_check(-1)
assert prev == 0
import t_subinterp_perbinding as m
assert m.interp_id() == {sub_override}
assert m.bump() == (1, 110)
assert m.bump() == (2, 120)
assert m.bump() == (3, 130)
c = m.get_cached()
assert type(c) is list
assert c == [{sub_override}]
c.append("override")
assert m.get_cached() is c
"""

assert _interpreters.exec(sub_legacy, INIT_LEGACY) is None
assert _interpreters.exec(sub_override, INIT_OVERRIDE) is None

# Main's counters and cached object are unaffected.
assert m.bump() == (3, 130)
assert m.get_cached() is main_cached
assert m.get_cached() == [0, "main"]

# Each subinterpreter keeps its own state across switches.
assert _interpreters.exec(
    sub_legacy,
    f"assert m.bump() == (2, 120)\nassert m.get_cached() == [{sub_legacy}, 'legacy']\n",
) is None
assert _interpreters.exec(
    sub_override,
    f"assert m.bump() == (4, 140)\nassert m.get_cached() == [{sub_override}, 'override']\n",
) is None

# 4. Concurrent GIL-released execution in per-binding image code pins the binding so
#    another binding never swaps static data underneath it, and PyGILState_Ensure from the
#    same binding does not deadlock.
errors = []


def run_worker(interp_id, expected_bss, expected_data):
    script = f"""
import threading
import t_subinterp_perbinding as m

# Spawn a second thread in the same subinterpreter to prove same-binding GIL acquisition
# is not deadlocked while this thread is pinned in hold_without_gil.
helper_done = []
def helper():
    helper_done.append(m.interp_id())

t = threading.Thread(target=helper)
t.start()
ok = m.hold_without_gil(40, True)
t.join()
assert ok, "static data changed while GIL was released"
assert helper_done == [{interp_id}], helper_done
assert m.bump() == ({expected_bss}, {expected_data})
"""
    exc = _interpreters.exec(interp_id, script)
    if exc is not None:
        errors.append((interp_id, exc.formatted))


t1 = threading.Thread(target=run_worker, args=(sub_legacy, 3, 130))
t2 = threading.Thread(target=run_worker, args=(sub_override, 5, 150))
t1.start()
t2.start()
# Main also competes for the C API lock concurrently.
assert m.hold_without_gil(30, True)
t1.join()
t2.join()
assert not errors, errors

# 5. Closing one subinterpreter leaves the other subinterpreter and main working.
_interpreters.destroy(sub_legacy)
assert _interpreters.exec(
    sub_override,
    f"assert m.bump() == (6, 160)\nassert m.get_cached() == [{sub_override}, 'override']\n",
) is None
assert m.bump() == (4, 140)
assert m.get_cached() is main_cached
assert m.get_cached() == [0, "main"]

_interpreters.destroy(sub_override)
assert m.bump() == (5, 150)
assert m.get_cached() is main_cached
assert m.get_cached() == [0, "main"]

# 6. Promotion must not overwrite static data while another binding's thread is detached in
#    that image's code — both before any C API lock exists (no subinterpreter bound yet) and
#    when a subinterpreter is already bound to the C API before main's thread detaches.
RACE_SCRIPT = """
import os, sys, threading, _interpreters

path = sys.argv[1]
prebind = sys.argv[2] == "prebind"
sys.path.insert(0, path)

sub = None
if prebind:
    # Bind the subinterpreter to the C API before main's thread detaches (so the C API lock
    # already exists, while t_subinterp_perbinding has not been promoted yet).
    sub = _interpreters.create("legacy")
    exc = _interpreters.exec(sub, f"import sys; sys.path.insert(0, {path!r}); import t_subinterp")
    assert exc is None, exc

import t_subinterp_perbinding as m
assert m.bump() == (1, 110)

r_fd, w_fd = os.pipe()
result = []

def watcher():
    result.append(m.watch_without_gil(300, w_fd))

t = threading.Thread(target=watcher)
t.start()
assert os.read(r_fd, 1) == b"1"
os.close(r_fd)
os.close(w_fd)

if sub is None:
    sub = _interpreters.create("legacy")
exc = _interpreters.exec(
    sub,
    f"import sys; sys.path.insert(0, {path!r}); import t_subinterp_perbinding as m; assert m.bump() == (1, 110)",
)
assert exc is None, exc
t.join()
_interpreters.destroy(sub)
assert result == [True], f"static data changed during promotion (prebind={prebind}): {result}"
assert m.bump() == (3, 130)
"""

for mode in ("no_lock", "prebind"):
    proc = subprocess.run(
        [sys.executable, "-c", RACE_SCRIPT, path, mode],
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, f"promotion race ({mode}) failed:\n{proc.stdout}\n{proc.stderr}"

# 7. Fairness / anti-starvation under tight loops of pinned GIL-releasing calls:
#    One subinterpreter loops a short GIL-releasing call for ~2 s; meanwhile main does
#    time.sleep(0.2) five times (each must return within 0.2 s + 100 ms) and a second
#    subinterpreter completes 50 C API calls before the 2 s loop finishes.
STARVATION_SCRIPT = """
import sys, threading, time, _interpreters

path = sys.argv[1]
sys.path.insert(0, path)

# Main imports nothing; K0's import binds main via PyInit_* in main (ADR 0113 §5).
k0 = _interpreters.create("legacy")
k1 = _interpreters.create("legacy")

for iid in (k0, k1):
    exc = _interpreters.exec(
        iid,
        f"import sys; sys.path.insert(0, {path!r}); import t_subinterp_perbinding as m; m.bump()",
    )
    assert exc is None, exc

started = threading.Event()
errors = []
k0_done_at = [0.0]
k1_done_at = [0.0]

def run_k0():
    started.set()
    exc = _interpreters.exec(
        k0,
        '''
import time
end = time.monotonic() + 2.0
iters = 0
while time.monotonic() < end:
    assert m.short_without_gil(200), "static data corrupted during pinned detach"
    iters += 1
assert iters > 50, f"too few iterations: {iters}"
''',
    )
    k0_done_at[0] = time.monotonic()
    if exc is not None:
        errors.append(("k0", exc.formatted))

def run_k1():
    exc = _interpreters.exec(
        k1,
        '''
for i in range(50):
    assert m.bump() == (i + 2, 110 + (i + 1) * 10)
''',
    )
    k1_done_at[0] = time.monotonic()
    if exc is not None:
        errors.append(("k1", exc.formatted))

t0 = threading.Thread(target=run_k0)
t0.start()
assert started.wait(timeout=2.0)
time.sleep(0.05)  # let K0 enter its tight GIL-releasing loop

t1 = threading.Thread(target=run_k1)
t1.start()

for i in range(5):
    s = time.monotonic()
    time.sleep(0.2)
    dt = time.monotonic() - s
    assert dt < 0.30, f"main sleep #{i} starved: took {dt:.3f}s (limit 0.30s)"

t1.join(timeout=3.0)
assert not t1.is_alive(), "K1 starved and did not finish"
t0.join(timeout=4.0)
assert not t0.is_alive(), "K0 did not finish"
assert not errors, errors
assert k1_done_at[0] < k0_done_at[0], (
    f"K1 finished after K0 ({k1_done_at[0] - k0_done_at[0]:.3f}s)"
)
_interpreters.destroy(k0)
_interpreters.destroy(k1)
"""

proc = subprocess.run(
    [sys.executable, "-c", STARVATION_SCRIPT, path],
    capture_output=True,
    text=True,
    timeout=6,
)
assert proc.returncode == 0, f"pinned starvation test failed:\n{proc.stdout}\n{proc.stderr}"
