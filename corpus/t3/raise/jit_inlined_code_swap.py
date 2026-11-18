# tier: 3
# features: functions, generators, exceptions, jit
# expect: stdout
# A function inlined into a hot loop (behind `yield from`, two calls deep) gets a new
# `__code__` from inside that loop; a KeyError restarts the generator after the swap. Later
# iterations must run the new code, and exits inside the callee rebuild it on its own code.


def leaf(x, i):
    if i > 2:
        x += 1
    return x * 1 - i


def middle(x, i):
    if i % 7 == 3:
        raise KeyError(i)
    return leaf(x, i) * 2


def replacement(x, i):
    return i * 100


def gen(n, s, out):
    for i in range(s, n):
        out.append(middle(i, i))
        if i == 2:
            leaf.__code__ = replacement.__code__
        yield i


def outer(n, s, out):
    r = yield from gen(n, s, out)
    return r


def drive(n):
    out = []
    g = outer(n, 0, out)
    restarts = 0
    while True:
        try:
            next(g)
        except KeyError as e:
            restarts += 1
            g = outer(n, e.args[0] + 1, out)
        except StopIteration:
            return restarts, out


print(drive(40))
