# RUN: %tiers %s
# STDOUT: ok
# Calls of functions with `*args` bind the positional arguments past the parameters into a
# fresh tuple, beside keyword-only parameters, defaults, `**kwargs` and bound receivers, and
# leave every error (a keyword naming a filled parameter, a missing keyword-only one) to the
# general binder.
import gc


def only(*args):
    return args


def lead(a, b=2, *args):
    return a, b, args


def kwonly(a, *args, k, m=5):
    return a, args, k, m


def everything(a, *args, k=0, **kw):
    return a, args, k, kw


class C:
    def method(self, x, *rest):
        return self, x, rest

    def bare(*args):
        return args


c = C()
for i in range(300):
    assert only() == (), "empty *args"
    assert only(i, "s") == (i, "s"), "only *args"
    assert lead(1) == (1, 2, ()), "a default"
    assert lead(1, 3, 4, i) == (1, 3, (4, i)), "past the parameters"
    assert kwonly(1, 2, 3, k=4) == (1, (2, 3), 4, 5), "keyword-only after *args"
    assert kwonly(1, 2, k=4, m=6) == (1, (2,), 4, 6), "keyword-only given"
    assert everything(1, 2, 3, k=9, z=i) == (1, (2, 3), 9, {"z": i}), "**kwargs beside *args"
    assert everything(1, 2, z=1) == (1, (2,), 0, {"z": 1}), "default keyword-only"
    s, x, rest = c.method(7, 8, 9)
    assert s is c and x == 7 and rest == (8, 9), "bound receiver"
    assert c.bare(1, 2) == (c, 1, 2), "a receiver that leads *args"
    try:
        lead(1, 2, 3, a=4)
        raise AssertionError("duplicate argument accepted")
    except TypeError as error:
        assert "multiple values" in str(error), error
    try:
        kwonly(1, 2, 3)
        raise AssertionError("missing keyword-only argument accepted")
    except TypeError as error:
        assert "'k'" in str(error), error

kept = 0
for i in range(2000):
    t = only([i], {"i": i}, "x" * (i % 7))
    kept += t[0][0] - t[1]["i"]
    if i % 500 == 0:
        gc.collect()
assert kept == 0, kept
print("ok")
