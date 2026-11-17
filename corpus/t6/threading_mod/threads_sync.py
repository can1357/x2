# tier: 6
# features: threading
# expect: stdout
# Condition, Event, Semaphore and Barrier across threads.
import threading

cond = threading.Condition()
items = []


def waiter():
    with cond:
        while not items:
            cond.wait()
        items.append("seen")


w = threading.Thread(target=waiter)
w.start()
with cond:
    items.append("go")
    cond.notify()
w.join()
print(items)
ev = threading.Event()
flags = []
threading.Thread(target=lambda: (flags.append("set"), ev.set())).start()
print(ev.wait(), flags)
sem = threading.Semaphore(2)
inside = []
peak = [0]
guard = threading.Lock()


def limited(i):
    with sem:
        with guard:
            inside.append(i)
            peak[0] = max(peak[0], len(inside))
        with guard:
            inside.remove(i)


ts = [threading.Thread(target=limited, args=(i,)) for i in range(6)]
for t in ts:
    t.start()
for t in ts:
    t.join()
print(peak[0] <= 2, inside)
barrier = threading.Barrier(3)
order = []
ts = [threading.Thread(target=lambda i=i: (order.append(("a", i)), barrier.wait(), order.append(("b", i)))) for i in range(3)]
for t in ts:
    t.start()
for t in ts:
    t.join()
print([k for k, _ in order[:3]], sorted(i for k, i in order if k == "b"))
