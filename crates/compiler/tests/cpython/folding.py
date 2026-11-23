def big_constants():
    a = 2**100
    b = "a" * 3
    c = (1, 2) + (3,)
    d = -(2**63)
    e = 1 << 70
    f = 10**20 // 7
    return a, b, c, d, e, f


def folded_tuples():
    x = (1, 2, 3)
    y = [1, 2, 3]
    z = {1, 2, 3}
    w = (1, (2, 3), "s", None)
    v = ("a", "b") * 2
    return x, y, z, w, v


def folded_unary():
    return -1, +2, ~3, -1.5, not True, -(-4)


def constant_conditions(x):
    if True:
        x += 1
    if 0:
        x += 2
    while 0:
        x += 3
    return x if 1 else -x


def assert_debug(x):
    assert x, f"bad {x}"
    assert isinstance(x, int)
    if __debug__:
        x += 1
    return x, __debug__


def membership(x):
    return x in (1, 2, 3), x not in [4, 5], x in {6, 7}, x in "abc"


def nan_constants():
    a = 1e300 * 1e300 * 0
    b = -1e300 * 1e300 * 0
    c = 1e300 * 1e300 * 0
    return a, b, c
