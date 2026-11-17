# tier: 3
# features: raise
# expect: stdout
import sys
import traceback

SHARED = ValueError("shared")

def leaf(i):
    raise ValueError(i)

def mid(i):
    return leaf(i + 1)

def top(i):
    return mid(i * 2)

def shared(i):
    raise SHARED

def frames(tb):
    return [(f.name, f.lineno, f.line) for f in traceback.extract_tb(tb)]

def named(n, f):
    total, last = 0, None
    for i in range(n):
        try:
            f(i)
        except ValueError as error:
            total += error.args[0] if error is not SHARED else 1
            total += sys.exception() is error
            last = error
    return total, frames(last.__traceback__)[-2:], sys.exception()

def unnamed(n, f):
    names = set()
    for i in range(n):
        try:
            f(i)
        except ValueError:
            names.add(type(sys.exception()).__name__)
    return sorted(names)

def prebuilt(n):
    for i in range(n):
        try:
            shared(i)
        except ValueError:
            pass
        try:
            raise SHARED
        except ValueError:
            pass
    return len(frames(SHARED.__traceback__))

for n in (3, 2000):
    for f in (leaf, mid, top, shared):
        print(n, f.__name__, named(n, f), unnamed(n, f))
    print(prebuilt(n))
    SHARED.__traceback__ = None
