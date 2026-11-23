def builtins_on_genexp(seq):
    a = all(x > 0 for x in seq)
    b = any(x for x in seq)
    c = tuple(x for x in seq)
    d = list(x * 2 for x in seq)
    e = set(x for x in seq)
    f = sorted(x for x in seq)
    return a, b, c, d, e, f


def keyword_calls(f, o, a, kw):
    f(a, b=1, c=2)
    o.m(a, key=a)
    o.m(*a)
    o.m(**kw)
    f(*a, *a, x=1, **kw, y=2)
    f(**kw, **kw)
    o.attr.chain.call(a)(a)
    return f(
        a,
        b=a,
    )


def method_calls_multiline(obj):
    return (obj
            .first()
            .second(1))


def many_args(f):
    return f(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
             21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32)


def displays(a, b):
    l = [*a, b, *b]
    t = (*a, b)
    s = {*a, b}
    d = {**a, 'k': b, **b}
    big = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
           21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, a]
    return l, t, s, d, big
