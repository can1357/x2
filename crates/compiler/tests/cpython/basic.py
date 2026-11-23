def empty():
    pass


def returns_constant():
    return 42


def returns_none():
    return None


def docstring():
    """A docstring."""
    return 1


def arithmetic(a, b, c):
    x = a + b * c - a / b
    y = a // b % c ** 2
    z = -a + ~b
    w = (a << 2) | (b >> 1) & c ^ a
    return x, y, z, w, a @ b


def augmented(a, b):
    a += b
    a -= 1
    a *= b
    a /= 2
    a //= b
    a %= 3
    a **= 2
    a <<= 1
    a >>= 1
    a &= b
    a |= b
    a ^= b
    return a


def comparisons(a, b, c):
    p = a < b
    q = a <= b <= c
    r = a == b != c
    s = a is b
    t = a is not None
    u = a in b
    v = a not in b
    return p, q, r, s, t, u, v


def boolean(a, b, c):
    x = a and b
    y = a or b or c
    z = not a
    return x if y else z


def attributes(obj, value):
    obj.x = value
    y = obj.y.z
    del obj.w
    return y


def subscripts(seq, i, j, value):
    seq[i] = value
    a = seq[i]
    b = seq[i:j]
    c = seq[i:]
    d = seq[::2]
    seq[i:j] = value
    del seq[i]
    return a, b, c, d


def calls(f, g, x, args, kwargs):
    f()
    f(x)
    f(x, 1, "two")
    g(x, key=1)
    f(*args)
    f(**kwargs)
    f(x, *args, key=2, **kwargs)
    return x.method(1, 2)


def globals_and_builtins(a):
    return len(a) + max(a) + GLOBAL


def if_else(a, b):
    if a:
        x = 1
    elif b:
        x = 2
    else:
        x = 3
    return x


def while_loop(n):
    total = 0
    while n > 0:
        total += n
        n -= 1
    return total


def while_break_continue(n):
    i = 0
    while True:
        i += 1
        if i % 2:
            continue
        if i > n:
            break
    else:
        i = -1
    return i


def for_loop(seq):
    total = 0
    for x in seq:
        total += x
    return total


def for_range(n):
    acc = 0.0
    for i in range(n):
        for j in range(i, n, 2):
            acc += i * j
    return acc


def for_else(seq, target):
    for i, x in enumerate(seq):
        if x == target:
            break
    else:
        return -1
    return i


def unpacking(pair, triple):
    a, b = pair
    c, *d = triple
    a, b = b, a
    x = y = a
    return a, b, c, d, x, y


def containers(a, b):
    t = (a, b)
    l = [a, b, 1]
    s = {a, b}
    d = {"a": a, "b": b}
    e = []
    f = {}
    g = (1, 2, 3)
    h = [1, 2, 3]
    return t, l, s, d, e, f, g, h


def constants():
    return 1, 2.5, -3, "s", b"b", None, True, False, ..., 10**3, 1j


def multiline_call(a,
                   b):
    return max(
        a,
        b,
    )


def ternary_chain(x):
    return "neg" if x < 0 else "zero" if x == 0 else "pos"


def assert_statement(x):
    assert x > 0
    assert x, "message"
    return x


def global_statement(v):
    global COUNTER
    COUNTER = v
    COUNTER += 1


def delete_local(a):
    b = a
    del b
    return a


def numba_style(a, b):
    n = a.shape[0]
    out = 0.0
    for i in range(n):
        if a[i] > b:
            out += a[i] * 2.0
        else:
            out -= 1
    return out
