def nested_comprehensions(m):
    rows = [[m[i][j] * 2 for j in range(len(m[i]))] for i in range(len(m))]
    pairs = {(i, j): v for i, row in enumerate(m) for j, v in enumerate(row) if v}
    flat = [v for row in m for v in row]
    return rows, pairs, flat


def comprehension_closures(seq, scale):
    adders = [lambda y, x=x: x + y + scale for x in seq]
    getters = [lambda: x * scale for x in seq]
    nested = [[lambda: (i, j) for j in seq] for i in seq]
    gens = [(x + y for y in seq) for x in seq]
    return adders, getters, nested, gens


def comprehension_shadowing(x, seq):
    y = [x for x in seq]
    z = [x for x in seq if x != x]
    return x, y, z


def cell_in_comprehension(seq):
    k = 1
    out = [lambda: k for _ in seq]
    k = 2
    return out


def nested_defs(a, b=2, *, c, d=4):
    def inner(x, y=a, *rest, z=b, w, **kw) -> int:
        return x + y + z + w + a + c
    async def ainner(q: "str" = d) -> None:
        return await q
    def no_closure(p, /, q, *, r=None):
        return p, q, r
    return inner, ainner, no_closure


def triple_nesting(n):
    def level1():
        def level2():
            def level3():
                return n
            return level3
        return level2
    return level1


def with_try_combos(cm, f):
    with cm as a, cm as b:
        try:
            f(a, b)
        except ValueError:
            with cm:
                return 1
        finally:
            f()
    try:
        with cm:
            pass
    except Exception as exc:
        raise RuntimeError() from exc
    else:
        return 2


def return_in_finally_loops(seq, f):
    for x in seq:
        try:
            if x:
                return x
        finally:
            f(x)
    while seq:
        try:
            continue
        except Exception:
            break
    return None


def star_calls(f, a, b, kw):
    f(*a)
    f(*a, b)
    f(b, *a)
    f(*a, *b)
    f(**kw)
    f(a, **kw)
    f(*a, **kw)
    f(x=1, **kw)
    return [*a, *b], (*a,), {*a}, {**kw, "x": 1}


def chained_conditions(a, b, c, d):
    if a < b <= c:
        pass
    if not (a == b != c):
        pass
    while a is not b is not c:
        a = b
    x = a < b < c < d
    return x and (a or b) and not c
