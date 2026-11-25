//! `_x2.interrupt(id, /)` through the `x2` CLI with the tracing JIT enabled (ADR 0206,
//! ADR 0209).
//!
//! Covers every acceptance scenario under `--jit=on --jit-hotloop=4`, verifying that hot
//! compiled loops and blocking natives (file locks and `os.system` included) raise
//! `KeyboardInterrupt` within 200 ms (300 ms for `os.system`) and leave the subinterpreter
//! reusable.

#![cfg(all(unix, not(target_os = "emscripten")))]

mod support;

use std::process::Command;

const SCRIPT: &str = r#"
import _interpreters
import _jit
import _x2
import concurrent.interpreters as ci
import os
import subprocess
import sys
import tempfile
import threading
import time

assert _jit.enabled() is True

interp = ci.create()
assert _x2.interrupt(interp.id) is False
interp.exec("ok = 1")
assert interp.call(eval, "ok") == 1

def check(label, code, *, wait_ready_sleep=0.02, limit_ms=200.0):
    ready = ci.create_queue()
    interp.prepare_main(ready=ready)
    out = [None]
    def runner():
        try:
            interp.exec(code)
            out[0] = ("ok", None)
        except ci.ExecutionFailed as exc:
            out[0] = ("failed", exc.excinfo)
    t = threading.Thread(target=runner)
    t.start()
    assert ready.get(timeout=5.0) == "go", label
    time.sleep(wait_ready_sleep)
    t0 = time.monotonic()
    assert _x2.interrupt(interp.id) is True, label
    t.join(timeout=5.0)
    elapsed_ms = (time.monotonic() - t0) * 1000.0
    assert not t.is_alive(), f"{label}: did not finish"
    assert out[0][0] == "failed", (label, out[0])
    assert out[0][1].type.__name__ == "KeyboardInterrupt", (label, out[0][1])
    assert elapsed_ms < limit_ms, f"{label}: {elapsed_ms:.1f} ms >= {limit_ms:.0f} ms"
    assert _x2.interrupt(interp.id) is False
    interp.exec("probe = 7")
    assert interp.call(eval, "probe") == 7

# Hot loop with JIT on: spin enough iterations to enter a compiled trace before interrupting.
check("hot_loop_jit", """
import _jit
assert _jit.enabled() is True
def spin():
    i = 0
    while True:
        i += 1
        if i == 1000:
            ready.put("go")
spin()
""", wait_ready_sleep=0.05)

check("time_sleep", """
import time
ready.put("go")
time.sleep(60)
""")

check("event_wait", """
import threading
ready.put("go")
threading.Event().wait()
""")

check("queue_get", """
import queue
ready.put("go")
queue.Queue().get()
""")

check("select_pipe", """
import os, select
r, w = os.pipe()
try:
    ready.put("go")
    select.select([r], [], [])
finally:
    os.close(r)
    os.close(w)
""")

check("os_waitpid", """
import os, subprocess
p = subprocess.Popen(['sleep', '60'])
try:
    ready.put("go")
    os.waitpid(p.pid, 0)
finally:
    p.kill()
    os.waitpid(p.pid, 0)
""")

# CPython's Popen.wait adds a fixed 250 ms _sigint_wait_secs grace wait after os.waitpid raises.
check("subprocess_run", """
import subprocess
ready.put("go")
subprocess.run(['sleep', '60'])
""", limit_ms=600.0)

# Locks held by another process: `flock` and `lockf` wait in system calls only a signal ends.
# BSD lets `flock` and `fcntl` locks of one file conflict, so each kind has its own file.
with tempfile.TemporaryDirectory() as scratch:
    flock_path = os.path.join(scratch, "flock")
    lockf_path = os.path.join(scratch, "lockf")
    holder = subprocess.Popen(
        [sys.executable, "-c", """
import fcntl, sys, time
a = open(sys.argv[1], 'w')
fcntl.flock(a, fcntl.LOCK_EX)
b = open(sys.argv[2], 'w')
fcntl.lockf(b, fcntl.LOCK_EX)
print('locked', flush=True)
time.sleep(60)
""", flock_path, lockf_path],
        stdout=subprocess.PIPE,
    )
    try:
        assert holder.stdout.readline() == b"locked\n"
        interp.prepare_main(flock_path=flock_path, lockf_path=lockf_path)
        for path, call in (
            ("flock_path", "fcntl.flock(f, fcntl.LOCK_EX)"),
            ("lockf_path", "fcntl.lockf(f, fcntl.LOCK_EX)"),
            ("lockf_path", "os.lockf(f.fileno(), os.F_LOCK, 0)"),
        ):
            check(call, f"""
import fcntl, os
f = open({path}, 'w')
try:
    ready.put("go")
    {call}
finally:
    f.close()
""")
    finally:
        holder.kill()
        holder.wait()

    # `os.system` keeps its status encoding and kills the shell's process group when
    # interrupted.
    interp.exec("import os\nassert os.system('exit 3') == 3 << 8")
    pid_path = os.path.join(scratch, "pid")
    interp.prepare_main(pid_path=pid_path)
    check("os_system", """
import os
ready.put("go")
os.system(f"sleep 60 & echo $! > {pid_path}; wait")
""", wait_ready_sleep=0.2, limit_ms=300.0)
    with open(pid_path) as f:
        sleeper = int(f.read())
    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        try:
            os.kill(sleeper, 0)
        except ProcessLookupError:
            break
        time.sleep(0.02)
    else:
        raise AssertionError("os.system's sleep survived the interrupt")

interp.close()
print("OK")
"#;

#[test]
fn x2_interrupt_works_with_jit_traces_and_blocking_natives() {
    let output = Command::new(support::x2())
        .args(["--jit=on", "--jit-hotloop=4", "-c", SCRIPT])
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.trim() == "OK",
        "x2 failed ({:?})\n--- stdout\n{stdout}\n--- stderr\n{stderr}",
        output.status
    );
}
