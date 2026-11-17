# tier: 6
# features: threading, queue, _thread
# expect: stdout
# Timed waits while another thread holds the resource: lock, RLock, Semaphore, Condition,
# Event, Queue.get/put and Thread.join time out and report it; then the holder lets go and
# the same waits succeed.
import queue
import threading

lock, rlock, sem = threading.Lock(), threading.RLock(), threading.Semaphore(1)
cond, event, release = threading.Condition(), threading.Event(), threading.Event()
held = threading.Event()


def holder():
    with lock, rlock, sem:
        held.set()
        release.wait()


t = threading.Thread(target=holder)
t.start()
held.wait()
print(lock.acquire(timeout=0.05), rlock.acquire(timeout=0.05), sem.acquire(timeout=0.05))
print(lock.acquire(blocking=False), rlock.acquire(False), sem.acquire(False))
with cond:
    print(cond.wait(0.05), cond.wait_for(lambda: False, timeout=0.02))
print(event.wait(0.05), event.is_set())
q = queue.Queue(maxsize=1)
q.put("full")
for attempt in (lambda: q.put("more", timeout=0.05), lambda: queue.Queue().get(timeout=0.05)):
    try:
        attempt()
    except (queue.Full, queue.Empty) as error:
        print(type(error).__name__)
t.join(timeout=0.05)
print(t.is_alive())
release.set()
t.join()
print(t.is_alive(), lock.acquire(timeout=5), rlock.acquire(timeout=5), sem.acquire(timeout=5))
lock.release(), rlock.release(), sem.release()


def notifier():
    with cond:
        cond.notify_all()


with cond:
    threading.Timer(0.01, notifier).start()
    print(cond.wait(30))
bar = threading.Barrier(3, timeout=30)
waiters = [threading.Thread(target=bar.wait) for _ in range(2)]
for w in waiters:
    w.start()
print(bar.wait() in (0, 1, 2), [w.join() for w in waiters], bar.broken)
