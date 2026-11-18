# tier: 4
# features: generators, jit
# expect: stdout
# A generator body calling helpers, consumed by next, send, for, list, yield from and a chain
# of three with helpers at each level (ADR 0117): exits in the helpers, results used after.
def scale(x, i):
    if i % 37 == 29:
        x = x * 1.0
    return x * 3 - i
def step(x, i):
    return scale(x, i) + 1
def body(n):
    acc = 0
    for i in range(n):
        got = yield step(i, i)
        if got is not None:
            acc += got
    return acc
def by_next(n):
    g = body(n)
    t = 0
    while True:
        try:
            v = next(g)
        except StopIteration as e:
            return t, e.value
        t += v
def by_send(n):
    g = body(n)
    t = next(g)
    try:
        while True:
            t += g.send(int(t) % 7)
    except StopIteration as e:
        return t, e.value
def by_for(n):
    t = 0
    for v in body(n):
        t += v
    return t
def chained(n):
    r = yield from body(n)
    yield r
def middle(n):
    for v in body(n):
        yield scale(int(v), 1)
def outer(n):
    yield from middle(n)
    return n
def by_chain(n):
    g = outer(n)
    t = 0
    while True:
        try:
            t += next(g)
        except StopIteration as e:
            return t, e.value
for n in (5, 60, 600):
    out = list(chained(n))
    print(n, by_next(n), by_send(n), by_for(n), len(out), out[-1], by_chain(n))
