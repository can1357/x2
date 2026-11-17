# tier: 1
# features: lists, list, sort
# expect: stdout
log = []


class N:
    def __init__(self, v):
        self.v = v

    def __lt__(self, other):
        log.append(("lt", self.v, other.v))
        return NotImplemented

    def __gt__(self, other):
        log.append(("gt", self.v, other.v))
        return self.v > other.v


class M(N):
    pass


def plain(x):
    if isinstance(x, tuple):
        return tuple(plain(y) for y in x)
    return x.v if isinstance(x, N) else x


def show(items, **kw):
    log.clear()
    out = sorted(items, **kw)
    print([plain(x) for x in out], log)


show([N(2), N(1), N(3)])
show([N(2), M(1), N(3)])
show([(N(2), 1), (N(1), 2)])
show([(1, N(2)), (1, N(1)), (0, N(5))])
show([(N(1), 1), (N(1), 0)], key=lambda t: t)
show([N(3), N(1)], key=lambda n: (n.v % 2, n))
show([(1, 2), (1,), (), (0, 9)])
show([((1,), 2), ((0,), 3)])
show([True, 1, False, 0, 1.0, 0.5])
show(["b", "a", "aa", ""], reverse=True)
show([2.0, float("nan"), 1.0, 0.5, float("nan"), -1.0])
show([[2], [1, 5], [1]])
