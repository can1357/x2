# tier: 4
# features: generators, finally, jit
# expect: stdout
# Yields inside try bodies (and inside an except clause, which a trace does not record) in
# recorded generator bodies; a generator left suspended in a try/finally is closed.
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
def plain(n):
    out = []
    for i in range(n):
        out.extend(g_exc(i))
        out.extend(g_try(i))
    return len(out), out[-6:]
print(plain(400))
print(sys.exception())
def fin(log):
    try:
        yield 1
        yield 2
    finally:
        log.append('f')
def drop(n):
    log = []
    for i in range(n):
        g = fin(log)
        for v in g:
            if v == 1:
                break
        g.close()
    return len(log)
print(drop(500))
