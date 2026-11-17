# tier: 6
# features: threading, queue
# expect: stdout
# Producer/consumer through a bounded queue.Queue, and SimpleQueue gets that wait for puts.
import threading
import queue

q = queue.Queue(maxsize=3)
out = []


def producer():
    for i in range(50):
        q.put(i)
    q.put(None)


def consumer():
    while (item := q.get()) is not None:
        out.append(item * 2)


p = threading.Thread(target=producer)
c = threading.Thread(target=consumer)
c.start()
p.start()
p.join()
c.join()
print(len(out), sum(out), out[:5], q.empty())
sq = queue.SimpleQueue()
t = threading.Thread(target=lambda: [sq.put(i) for i in range(5)])
t.start()
print([sq.get() for _ in range(5)])
t.join()
try:
    sq.get(timeout=0.01)
except queue.Empty:
    print("empty")
