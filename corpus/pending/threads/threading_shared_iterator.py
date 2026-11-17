# tier: 4
# features: py315, threading, iterators
# expect: stdout
# A serialized iterator shared by several threads hands out each item once.
import threading
shared = threading.serialize_iterator(iter(range(2000)))
results = [[] for _ in range(4)]
def worker(slot):
    for value in shared:
        results[slot].append(value)
threads = [threading.Thread(target=worker, args=(i,)) for i in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
everything = sorted(v for part in results for v in part)
print(len(everything), everything == list(range(2000)), sum(everything))
print(all(part == sorted(part) for part in results))
copies = threading.concurrent_tee(iter(range(500)), 3)
totals = [0, 0, 0]
def consume(i):
    totals[i] = sum(copies[i])
ts = [threading.Thread(target=consume, args=(i,)) for i in range(3)]
for t in ts:
    t.start()
for t in ts:
    t.join()
print(totals)
