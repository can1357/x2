# tier: 4
# features: py315, contextlib, generators
# expect: stdout
# 3.15: a contextmanager used as a decorator on a generator function keeps
# the context open for the whole iteration, not just the call.
import contextlib
log = []
@contextlib.contextmanager
def tracked(name):
    log.append(f"enter {name}")
    try:
        yield
    finally:
        log.append(f"exit {name}")
@tracked("gen")
def numbers(n):
    for i in range(n):
        log.append(f"yield {i}")
        yield i
    return "finished"
it = numbers(2)
print(type(it).__name__, log)
print(next(it), log)
print(list(it), log)
log.clear()
it = numbers(5)
next(it)
it.close()
print("closed early", log)
log.clear()
def delegate():
    result = yield from numbers(1)
    log.append(f"result {result}")
print(list(delegate()), log)
@tracked("plain")
def plain(x):
    log.append("body")
    return x * 2
log.clear()
print(plain(21), log)
print(numbers.__name__, numbers.__wrapped__.__name__)
