# tier: 4
# features: generators, jit
# expect: stdout
# Generators driven by next(g) whose bodies call Python helpers (ADR 0117): exits inside the
# helpers resume the body under next()'s frame (yield falls through after the call, the end
# raises StopIteration at the call), directly and through yield from.
def h1(x, i):
    if i > 3:
        x = x + 0.5 if i % 7 == 0 else x
    return x * 1 - i
def h2(x, i):
    return h1(x, i) * 2
def gen(n, s):
    for i in range(s, n):
        yield h2(i, i)
def outer(n, s):
    r = yield from gen(n, s)
    yield 'end'
    return r
def drain(make, n):
    g = make(n, 0)
    out = []
    while True:
        try:
            out.append(next(g))
        except KeyError:
            pass
        except StopIteration:
            return out
def run(n):
    try:
        g = outer(n, 0)
        total = 0
        while True:
            v = next(g)
            if v != 'end':
                total += v
    except StopIteration as e:
        return total, e.value
for n in (6, 40, 400):
    a = drain(gen, n)
    b = drain(outer, n)
    print(n, len(a), sum(a), b[-1], run(n))
