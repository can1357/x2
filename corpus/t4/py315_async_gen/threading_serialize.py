# tier: 4
# features: py315, threading, iterators
# expect: stdout
# threading.serialize_iterator and concurrent_tee (new in 3.15), single thread.
import threading, itertools
def gen():
    received = yield "first"
    while True:
        received = yield f"got {received}"
s = threading.serialize_iterator(gen())
print(type(s).__name__, iter(s) is s)
print(next(s), s.send(1), s.send("two"))
try:
    s.throw(ValueError("stop"))
except ValueError as exc:
    print("ValueError", exc)
print(s.close())
plain = threading.serialize_iterator([1, 2, 3])
print(list(plain), list(plain))
try:
    plain.send(1)
except AttributeError as exc:
    print("AttributeError", type(exc).__name__)
a, b, c = threading.concurrent_tee(iter(range(5)), 3)
print(next(a), next(a), next(b), list(c), list(a), list(b))
print(threading.concurrent_tee([1], 0))
try:
    threading.concurrent_tee([1], -1)
except ValueError as exc:
    print("ValueError", exc)
counter = threading.synchronized_iterator(itertools.count)
it = counter(5, 5)
print(type(it).__name__, next(it), next(it), next(it))
@threading.synchronized_iterator
def squares(n):
    for i in range(n):
        yield i * i
print(list(squares(4)), squares.__name__)
