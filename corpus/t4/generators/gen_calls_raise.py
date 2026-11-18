# tier: 4
# features: generators, exceptions, jit
# expect: stdout
# Generator bodies that call helpers which raise (ADR 0117): a KeyError caught in the body, a
# ValueError escaping the body into next(), exceptions thrown in with throw() while the body
# calls helpers, the generators' state and return values used afterwards.
def check(x, i):
    if i % 41 == 40:
        raise ValueError(i)
    return x + i
def lookup(d, i):
    return d[i] * 2
def caught_inside(n):
    d = {i: i for i in range(0, n, 3)}
    t = 0
    for i in range(n):
        try:
            v = lookup(d, i)
        except KeyError:
            v = -1
        t += v
        yield t
def escapes(n):
    for i in range(n):
        yield check(i, i)
def consume_escaping(n):
    t = 0
    g = escapes(n)
    while True:
        try:
            t += next(g)
        except ValueError as e:
            return t, e.args, g.gi_frame is None
        except StopIteration:
            return t, None, g.gi_frame is None
def thrown(n):
    t = 0
    for i in range(n):
        try:
            yield check(t, 1)
        except LookupError as e:
            t += e.args[0] + i
    return t
def consume_thrown(n):
    g = thrown(n)
    s = next(g)
    k = 0
    try:
        while True:
            k += 1
            s += g.throw(IndexError(k)) if k % 5 == 0 else next(g)
    except StopIteration as e:
        return s, e.value, k
for n in (5, 60, 600):
    print(n, sum(caught_inside(n)), consume_escaping(n), consume_thrown(n))
