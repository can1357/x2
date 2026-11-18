# tier: 1
# features: jit, natives
# expect: stdout
# Native calls a trace runs through their trace bodies, refusing on some iterations: bisect
# over lists whose item kinds change, bytearray.append of out-of-range values (raises), and
# `with` on a lock that is sometimes already held by the same thread (an RLock).
import bisect
import threading


def run(n):
    total = 0
    errors = 0
    data = []
    buf = bytearray()
    lock = threading.RLock()
    for i in range(n):
        xs = [1, 3, 5, 7] if i % 5 else [1.5, 3, 5.5, "x"][:3]
        total += bisect.bisect_left(xs, i % 8)
        bisect.insort(data, i % 13)
        try:
            buf.append(i % 300)
        except ValueError:
            errors += 1
        if i % 7 == 0:
            lock.acquire()
        with lock:
            total += 1
        if i % 7 == 0:
            lock.release()
    return total, errors, len(data), sum(data[:20]), len(buf), sum(buf) % 1000


print(run(3000))
