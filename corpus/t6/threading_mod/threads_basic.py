# tier: 6
# features: threading, _thread
# expect: stdout
# Threads run, join, keep their names, and a lock keeps a shared counter exact.
import threading
import _thread

counter = 0
lock = threading.Lock()


def work(n):
    global counter
    for _ in range(n):
        with lock:
            counter += 1


threads = [threading.Thread(target=work, args=(20000,), name=f"w{i}") for i in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
print(counter, [t.is_alive() for t in threads], sorted(t.name for t in threads))

seen = {}


def record(i):
    me = threading.current_thread()
    seen[i] = (me.name, me is not threading.main_thread(), threading.get_ident() == me.ident)


ts = [threading.Thread(target=record, args=(i,), name=f"r{i}") for i in range(3)]
for t in ts:
    t.start()
for t in ts:
    t.join()
print(sorted(seen.items()))
print(threading.active_count(), threading.current_thread() is threading.main_thread())

done = _thread.allocate_lock()
done.acquire()
result = []


def low(a, b, c=0):
    result.append(a + b + c)
    done.release()


print(type(_thread.start_new_thread(low, (1, 2), {"c": 3})).__name__)
done.acquire()
print(result)
r = threading.RLock()
with r:
    with r:
        print(r._is_owned(), r._recursion_count())
print(threading.Thread(target=print).daemon, threading.main_thread().name)
