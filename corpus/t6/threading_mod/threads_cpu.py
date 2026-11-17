# tier: 6
# features: threading, sys
# expect: stdout
# CPU-bound threads all finish: the GIL is handed over at safepoints (loops and calls).
import threading
import sys

sys.setswitchinterval(0.0001)
print(sys.getswitchinterval())
results = {}


def crunch(name, n):
    total = 0
    for i in range(n):
        total += i * i % 7
    results[name] = total


def fib(n):
    return n if n < 2 else fib(n - 1) + fib(n - 2)


ts = [threading.Thread(target=crunch, args=(f"c{i}", 200000 + i)) for i in range(3)]
ts.append(threading.Thread(target=lambda: results.__setitem__("fib", fib(21))))
for t in ts:
    t.start()
for t in ts:
    t.join()
print(sorted(results.items()))
sys.setswitchinterval(0.005)
