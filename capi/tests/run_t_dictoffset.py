import functools
import sys

sys.path.insert(0, sys.argv[1])
import t_dictoffset as m

t = m.Thing()
t.a = 1
print(sorted(t.__dict__), t.a, t.peek("a"))
t.b = 2
x = t.__dict__
t.c = 3
print(sorted(t.__dict__), sorted(x), t.peek("c"), x is t.__dict__)
t.__dict__.update(d=4)
print(t.d, t.peek("d"))


def impl(value):
    """impl doc"""
    return value


w = functools.wraps(impl)(m.Thing())
print(w.__name__, w.__qualname__, w.__doc__, w.__wrapped__ is impl, sorted(w.__dict__))
del t.a
print(sorted(t.__dict__), t.peek("a"))
try:
    t.a
except AttributeError as e:
    print("AttributeError", e)
