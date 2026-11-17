import gc
import sys
import threading
import time

sys.path.insert(0, sys.argv[1])
import t_threads as m

main_ident = threading.get_ident()

# A C thread calling back into Python through PyGILState_Ensure.
seen = []


def callback(i):
    thread = threading.current_thread()
    seen.append((i, threading.get_ident() != main_ident, type(thread).__name__))
    return i * 2


print("c thread", m.call_from_c_thread(callback, 5))
print("c thread calls", [entry[0] for entry in seen], all(entry[1] for entry in seen),
      sorted({entry[2] for entry in seen}))

# A thread started by PyThread_start_new_thread.
ran = []
print("start_new_thread", m.start_new_thread(lambda: ran.append(threading.get_ident())))
print("started ran", len(ran), ran and ran[0] != main_ident)

# Two Python threads inside a C function that releases the GIL overlap.
start = time.monotonic()
workers = [threading.Thread(target=m.sleep_released, args=(300,)) for _ in range(2)]
for worker in workers:
    worker.start()
for worker in workers:
    worker.join()
elapsed = time.monotonic() - start
print("overlap", elapsed < 0.55)

# Python runs while a C function holds the GIL released.
ticks = []
stop = threading.Event()


def ticker():
    while not stop.is_set():
        ticks.append(1)
        time.sleep(0.005)


t = threading.Thread(target=ticker)
t.start()
m.sleep_released(200)
stop.set()
t.join()
print("python ran meanwhile", len(ticks) > 5)

# A buffer used with the GIL released stays valid while other threads allocate and collect.
data = bytearray(range(256)) * 4096
expected = sum(data) * 20
stop = threading.Event()


def churn():
    while not stop.is_set():
        junk = [[i] * 10 for i in range(2000)]
        del junk
        gc.collect()


churners = [threading.Thread(target=churn) for _ in range(2)]
for c in churners:
    c.start()
results = []
for _ in range(3):
    results.append(m.sum_released(data, 20))
stop.set()
for c in churners:
    c.join()
print("buffer sums", all(r == expected for r in results))

# Per-thread PyThreadState and its dict.
infos = {}


def info(name):
    infos[name] = (m.tstate_info(), m.tstate_info())


info("main")
t = threading.Thread(target=info, args=("thread",))
t.start()
t.join()
main_first, main_again = infos["main"]
thread_first, thread_again = infos["thread"]
print("tstate ids differ", main_first[0] != thread_first[0])
print("tstate stable", main_first == main_again, thread_first == thread_again)
print("tstate dict per thread", main_first[1] == main_first[0], thread_first[1] == thread_first[0])
print("gilstate", main_first[2:], thread_first[2:])

# Py_AddPendingCall from a C thread runs the callback on the main thread.
called = []
m.add_pending_from_thread(lambda: called.append(threading.current_thread() is threading.main_thread()))
deadline = time.monotonic() + 5
while not called and time.monotonic() < deadline:
    time.sleep(0.001)
print("pending call", called)

# Thread-specific storage and a PyThread lock across threads.
print("tss and lock", m.tss_and_lock())

# Many C threads at once, interleaved with Python threads.
counts = []
lock = threading.Lock()


def bump(i):
    with lock:
        counts.append(i)


def py_side():
    m.call_from_c_thread(bump, 50)


pool = [threading.Thread(target=py_side) for _ in range(4)]
for p in pool:
    p.start()
for p in pool:
    p.join()
print("many", len(counts))
