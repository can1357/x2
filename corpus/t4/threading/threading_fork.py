# tier: 4
# features: py315, threading, fork
# expect: stdout
# os.fork in a multi-threaded process: the child keeps only the forking thread (which
# becomes the main thread), joins of the others return, locks are usable, the
# register_at_fork hooks run in order and the parent gets the DeprecationWarning.
import os, sys, re, threading, warnings
order = []
os.register_at_fork(before=lambda: order.append("b1"), after_in_child=lambda: order.append("c1"), after_in_parent=lambda: order.append("p1"))
os.register_at_fork(before=lambda: order.append("b2"), after_in_child=lambda: order.append("c2"), after_in_parent=lambda: order.append("p2"))
ev = threading.Event()
t = threading.Thread(target=ev.wait, daemon=True); t.start()
lock = threading.Lock()
def child_report():
    print("child", order, threading.active_count(), threading.current_thread() is threading.main_thread(),
          len(sys._current_frames()), sorted(x.name for x in threading.enumerate()), flush=True)
    t.join(); print("joined", t.is_alive(), flush=True)
    print(lock.acquire(timeout=1), flush=True)
with warnings.catch_warnings(record=True) as w:
    warnings.simplefilter("always")
    pid = os.fork()
    if pid == 0:
        child_report(); os._exit(3)
print([re.sub(r"pid=\d+", "pid=N", str(x.message)) for x in w], [x.category.__name__ for x in w])
print("parent", order, os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
res = []
def fork_in_thread():
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        p = os.fork()
    if p == 0:
        try:
            print("c2", threading.current_thread().name, threading.current_thread() is threading.main_thread(), threading.active_count(), flush=True)
            import signal; signal.set_wakeup_fd(-1); print("wakeup ok", flush=True)
            t.join(); print("joined", flush=True)
            th = threading.Thread(target=lambda: print("new thread in child", flush=True)); th.start(); th.join()
        finally:
            os._exit(0)
    res.append(os.waitstatus_to_exitcode(os.waitpid(p, 0)[1]))
th = threading.Thread(target=fork_in_thread, name="Forker"); th.start(); th.join(); print(res)
warnings.simplefilter("error")
try:
    pid = os.fork()
    if pid == 0:
        os._exit(0)
except DeprecationWarning as e:
    print("raised", re.sub(r"pid=\d+", "pid=N", str(e)))
os.wait()
ev.set(); t.join()
pid = os.fork()
if pid == 0:
    os._exit(5)
print("single-threaded", os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
import multiprocessing as mp
def square(q, x): q.put(x * x)
ctx = mp.get_context("fork")
q = ctx.Queue(); p = ctx.Process(target=square, args=(q, 7)); p.start()
print("mp", q.get(timeout=10)); p.join(); print("exit", p.exitcode)
