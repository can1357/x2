# tier: 6
# features: threading, _thread, import
# expect: stdout
# Locks made before `_thread`/`threading` are imported again keep working (reentrancy, kind).
import sys
import _thread
import threading

old_rlock = threading.RLock()
old_lock = threading.Lock()
old_cond = threading.Condition()
_thread.stack_size(1 << 20)
for name in ("threading", "_thread"):
    del sys.modules[name]
import _thread as thread2
import threading as threading2

print("new modules:", thread2 is not _thread, threading2 is not threading)
print("stack size kept:", thread2.stack_size())
thread2.stack_size(0)
with old_rlock:
    print("reentrant:", old_rlock.acquire(timeout=1))
    old_rlock.release()
print("rlock repr:", repr(old_rlock).split(" object")[0])
print("lock blocks:", old_lock.acquire(), old_lock.acquire(timeout=0.01))
old_lock.release()
with old_cond:
    print("condition notify:", old_cond.notify() is None)

results = []
def worker():
    with old_rlock:
        with old_rlock:
            results.append(threading2.current_thread().name)
t = threading2.Thread(target=worker, name="after-reimport")
t.start()
t.join()
print("thread ran:", results)

import atexit
def at_exit():
    with old_rlock:
        with old_rlock:
            print("atexit with the old RLock: ok")
atexit.register(at_exit)
