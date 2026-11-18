# tier: 4
# features: generators, exceptions, jit
# expect: stdout
# A resumed generator whose code has handlers returns in a recorded body: its own
# handled-exception entry is empty (or it was suspended inside an except clause, which a
# trace must not take as empty); sys.exception() inside and outside stays exact.
import sys
def g_try(n):
    try:
        x = yield n
    except KeyError:
        x = -1
    return n * 2 + (x or 0)
def g_exc(i):
    try:
        raise ValueError(i)
    except ValueError:
        yield type(sys.exception()).__name__
    yield sys.exception()
    return i
def g_outer(i):
    yield type(sys.exception()).__name__
    try:
        yield i
    finally:
        i += 1
    return i
def deleg(n):
    a = yield from g_try(n)
    b = yield from g_exc(n)
    c = yield from g_outer(n)
    return a + b + c
def run(n):
    total, seen = 0, set()
    for i in range(n):
        g = deleg(i)
        try:
            v = next(g)
            while True:
                seen.add(v if isinstance(v, str) or v is None else 'int')
                v = g.send(i % 3 or None)
        except StopIteration as e:
            total += e.value
    return total, sorted(seen, key=str)
print(run(600))
try:
    raise KeyError('outer')
except KeyError:
    print(run(300))
    print(type(sys.exception()).__name__)
