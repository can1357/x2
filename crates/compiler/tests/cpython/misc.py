import os


def walrus(seq):
    if (n := len(seq)) > 3:
        return n
    return [y for x in seq if (y := x * 2)]


def imports():
    import os.path
    import collections.abc as abc
    from os import path as p, sep
    from . import sibling
    return os, abc, p, sep, sibling


def try_star(f):
    try:
        f()
    except* ValueError as e:
        print(e)
    except* TypeError:
        pass


def decorated(d, e):
    @d
    @e(1)
    def inner(x: int, *args: str, y: float = 1.0, **kw) -> None:
        pass
    return inner


def chained(a, b, c):
    if a < b < c:
        return 1
    while a and not b or c:
        a -= 1
    else:
        b = 2
    return a if b else c


def deletes(a):
    global G
    del G
    x = a
    del x, a


def nonlocals():
    x = 0
    def inc():
        nonlocal x
        x += 1
    return inc


def comprehension_cells(seq):
    fs = [lambda: x for x in seq]
    total = sum([x for x in seq])
    return fs, total, {k: v for k, v in seq}


def debug_const():
    if __debug__:
        return __debug__
    return 0


def slices(a, i):
    return a[1:2], a[::-1], a[i:], a[:i:2], a[1:i]


def aug_slices(a, i, j):
    a[i:j] += 1
    a.b += 2
    a[i] -= 3


def loops_in_try(seq):
    for x in seq:
        with x:
            if x:
                break
            continue
    try:
        return seq
    finally:
        for y in seq:
            pass


def unpack_star(a):
    first, *rest, last = a
    [b, (c, d)] = a
    return first, rest, last, b, c, d


def uses_module_import(x):
    return os.path.join(x)
