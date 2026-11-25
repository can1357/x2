//! `_x2.interrupt(id, /)` (ADR 0206): interrupting a subinterpreter running in another thread
//! across busy loops and blocking natives (`time.sleep`, `threading.Event`, `queue.Queue`,
//! `select.select`, `select.poll`, `selectors`, `socket`, `subprocess.run`, `_interpchannels`),
//! error validation, idle behaviour, thread targeting and reuse after interruption.
//!
//! Budget: one deep Match-driver interpreter running the full Python scenario suite.

#![cfg(all(unix, not(target_os = "emscripten")))]

mod support;

use std::sync::{Mutex, PoisonError};

use objects::{Gc, dict, intern};
use vm::{call, function};

static PROCESS: Mutex<()> = Mutex::new(());

fn run(source: &str) {
    let _guard = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut interp = support::start(support::deep_config());
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, source, "<x2 interrupt test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("main");
    dict::setitem(&mut vm.rt, namespace, key, main).expect("module name");
    let builtins = vm.builtins();
    let func = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn x2_interrupt_wakes_loops_and_blocking_natives_and_preserves_reuse() {
    support::deep(|| {
        run(r#"
import _interpreters
import _x2
import concurrent.interpreters as ci
import queue
import threading
import time

# 1. Idle target returns False and leaves nothing pending for the next exec.
interp = ci.create()
assert _x2.interrupt(interp.id) is False
assert _x2.interrupt(interp.id) is False
interp.exec("x = 41 + 1")
assert interp.call(eval, "x") == 42

# 2. Error cases: caller's own interpreter, unknown id, invalid id values.
try:
    _x2.interrupt(0)
except RuntimeError:
    pass
else:
    raise AssertionError("_x2.interrupt(0) from main did not raise RuntimeError")

try:
    _x2.interrupt(999_999)
except _interpreters.InterpreterNotFoundError:
    pass
else:
    raise AssertionError("unknown id did not raise InterpreterNotFoundError")

try:
    _x2.interrupt("bad")
except TypeError:
    pass
else:
    raise AssertionError("non-int id did not raise TypeError")

try:
    _x2.interrupt(-1)
except ValueError:
    pass
else:
    raise AssertionError("negative id did not raise ValueError")

# Self-interrupt from inside a subinterpreter raises RuntimeError; interrupting main (0) returns False.
interp.exec("""
import _interpreters, _x2
me = _interpreters.get_current()[0]
try:
    _x2.interrupt(me)
except RuntimeError:
    pass
else:
    raise AssertionError("self interrupt did not raise RuntimeError")
assert _x2.interrupt(0) is False
""")

# Helper: start a subinterpreter exec on a background thread, wait for its ready signal on a
# cross-interpreter queue, interrupt it from the main thread, assert KeyboardInterrupt within
# ~200 ms, and verify the subinterpreter still runs subsequent execs normally.
def check_interrupt(label, script, *, limit_s=0.2):
    ready = ci.create_queue()
    interp.prepare_main(ready=ready)
    result = [None]
    def runner():
        try:
            interp.exec(script)
            result[0] = ("ok", None)
        except ci.ExecutionFailed as exc:
            result[0] = ("failed", exc.excinfo)
        except BaseException as exc:
            result[0] = ("other", exc)
    t = threading.Thread(target=runner)
    t.start()
    msg = ready.get(timeout=5.0)
    assert msg == "go", (label, msg)
    # Brief yield so the subinterpreter enters the blocking call after signalling ready.
    time.sleep(0.02)
    t0 = time.monotonic()
    signalled = _x2.interrupt(interp.id)
    assert signalled is True, (label, signalled)
    t.join(timeout=5.0)
    elapsed = time.monotonic() - t0
    assert not t.is_alive(), f"{label}: thread hung after interrupt"
    kind, info = result[0]
    assert kind == "failed", (label, kind, info)
    assert info.type.__name__ == "KeyboardInterrupt", (label, info)
    assert elapsed < limit_s, f"{label}: took {elapsed * 1000:.1f} ms (limit {limit_s * 1000:.0f} ms)"
    # Verify idle returns False and subinterpreter runs a following exec normally.
    assert _x2.interrupt(interp.id) is False, f"{label}: still busy after join"
    interp.exec("after_ok = 123")
    assert interp.call(eval, "after_ok") == 123, f"{label}: follow-up exec failed"

# 3. Hot loop
check_interrupt("hot_loop", """
ready.put("go")
n = 0
while True:
    n += 1
""")

# 4. time.sleep(60)
check_interrupt("time_sleep", """
import time
ready.put("go")
time.sleep(60)
""")

# 5. threading.Event().wait()
check_interrupt("event_wait", """
import threading
ev = threading.Event()
ready.put("go")
ev.wait()
""")

# 6. queue.Queue().get()
check_interrupt("queue_get", """
import queue
q = queue.Queue()
ready.put("go")
q.get()
""")

# 7. _queue.SimpleQueue().get()
check_interrupt("simple_queue_get", """
import queue
q = queue.SimpleQueue()
ready.put("go")
q.get()
""")

# 8. select.select on an idle pipe
check_interrupt("select_pipe", """
import os, select
r, w = os.pipe()
try:
    ready.put("go")
    select.select([r], [], [])
finally:
    os.close(r)
    os.close(w)
""")

# 9. select.poll and selectors.DefaultSelector on an idle pipe
check_interrupt("poll_pipe", """
import os, select
r, w = os.pipe()
try:
    p = select.poll()
    p.register(r, select.POLLIN)
    ready.put("go")
    p.poll()
finally:
    os.close(r)
    os.close(w)
""")

check_interrupt("selectors_pipe", """
import os, selectors
r, w = os.pipe()
sel = selectors.DefaultSelector()
try:
    sel.register(r, selectors.EVENT_READ)
    ready.put("go")
    sel.select()
finally:
    sel.close()
    os.close(r)
    os.close(w)
""")

# 10. Blocking socket I/O (recv on idle socketpair)
check_interrupt("socket_recv", """
import socket
a, b = socket.socketpair()
try:
    ready.put("go")
    a.recv(16)
finally:
    a.close()
    b.close()
""")

# 11. Direct os.waitpid on a running child (wakes immediately via kqueue/pidfd, < 200 ms)
# and subprocess.run(['sleep', '60']) (wakes os.waitpid immediately, then CPython's
# Popen.wait performs its fixed 250 ms _sigint_wait_secs grace wait before killing the child).
check_interrupt("os_waitpid", """
import os, subprocess
p = subprocess.Popen(['sleep', '60'])
try:
    ready.put("go")
    os.waitpid(p.pid, 0)
finally:
    p.kill()
    os.waitpid(p.pid, 0)
""")

check_interrupt("subprocess_run", """
import subprocess
ready.put("go")
subprocess.run(['sleep', '60'])
""", limit_s=0.6)

# 12. concurrent.interpreters.Queue.get() and _interpchannels blocking send
check_interrupt("interpqueue_get", """
import concurrent.interpreters as ci
q = ci.create_queue()
ready.put("go")
q.get()
""")

check_interrupt("interpchannel_send", """
import _interpchannels
cid = _interpchannels.create()
try:
    ready.put("go")
    _interpchannels.send(cid, b"hello", blocking=True)
finally:
    _interpchannels.destroy(cid)
""")

# 13. Catching KeyboardInterrupt inside the subinterpreter consumes it cleanly (does not re-fire).
ready = ci.create_queue()
done = ci.create_queue()
interp.prepare_main(ready=ready, done=done)
def run_caught():
    interp.exec("""
import time
ready.put("go")
try:
    time.sleep(60)
except KeyboardInterrupt:
    time.sleep(0.01)
    done.put("caught_and_continued")
""")
t = threading.Thread(target=run_caught)
t.start()
assert ready.get(timeout=5.0) == "go"
time.sleep(0.02)
assert _x2.interrupt(interp.id) is True
assert done.get(timeout=5.0) == "caught_and_continued"
t.join(timeout=5.0)
assert not t.is_alive()

# 14. Threads started with threading inside the subinterpreter are NOT targeted.
ready = ci.create_queue()
worker_done = ci.create_queue()
interp.prepare_main(ready=ready, worker_done=worker_done)
def run_with_child_thread():
    interp.exec("""
import threading, time
stop_child = threading.Event()
def worker():
    try:
        stop_child.wait(timeout=5.0)
        worker_done.put("child_ok")
    except KeyboardInterrupt:
        worker_done.put("child_interrupted")
wt = threading.Thread(target=worker)
wt.start()
ready.put("go")
try:
    time.sleep(60)
except KeyboardInterrupt:
    stop_child.set()
    wt.join(timeout=5.0)
    worker_done.put("main_interrupted")
""")
t = threading.Thread(target=run_with_child_thread)
t.start()
assert ready.get(timeout=5.0) == "go"
time.sleep(0.02)
assert _x2.interrupt(interp.id) is True
t.join(timeout=5.0)
assert not t.is_alive()
msgs = [worker_done.get(timeout=5.0), worker_done.get(timeout=5.0)]
assert sorted(msgs) == ["child_ok", "main_interrupted"], msgs

interp.close()

# Destroyed interpreter raises InterpreterNotFoundError.
try:
    _x2.interrupt(interp.id)
except _interpreters.InterpreterNotFoundError:
    pass
else:
    raise AssertionError("destroyed id did not raise InterpreterNotFoundError")
"#);
    });
}
