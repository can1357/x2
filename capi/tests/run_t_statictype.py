import sys

sys.path.insert(0, sys.argv[1])
import t_statictype as m

Vec = m.Vec


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


a, b = Vec(1, 2), Vec(x=3)
print(repr(a), str(b), f"{a}", Vec())
show("a + b", lambda: a + b)
show("a * 3", lambda: a * 3)
show("3 * a", lambda: 3 * a)
show("a * 'x'", lambda: a * "x")
show("-a", lambda: -a)
show("abs(-a)", lambda: abs(-a))
show("bool", lambda: (bool(a), bool(Vec())))
show("index", lambda: ([10, 11, 12] * 5)[Vec(1, 2)])
show("operator.index", lambda: __import__("operator").index(a))
show("a + 1", lambda: a + 1)
c = Vec(1, 1)
c += Vec(2, 2)
print("c +=", c)
show("len", lambda: len(a))
show("a[0], a[1], a[-1]", lambda: (a[0], a[1], a[-1]))
show("a['y']", lambda: a["y"])
show("a['z']", lambda: a["z"])
show("a[5]", lambda: a[5])
show("list(a)", lambda: list(a))
show("iter type", lambda: type(iter(a)).__name__)
show("2 in a", lambda: (2 in a, 5 in a, "s" in a))
d = Vec(0, 0)
d[0] = 7
d[1] = 8
show("setitem", lambda: d)
show("setitem bad", lambda: d.__setitem__(2, 1))
show("delitem", lambda: d.__delitem__(0))
show("compare", lambda: (a == Vec(1, 2), a != b, a < b, a <= b, b > a, a >= b))
show("compare other", lambda: a == 1)
show("compare lt other", lambda: a < 1)
show("hash equal", lambda: hash(a) == hash(Vec(1, 2)))
show("set", lambda: len({a, Vec(1, 2), b}))
show("call", lambda: (a(), a(3)))
show("call kw", lambda: a(k=1))
show("getattro", lambda: a.magic)
show("missing attr", lambda: a.nope)
show("members", lambda: (a.weight, a.label, a.raw_x))
a.weight = 2.5
a.label = "lbl"
show("members set", lambda: (a.weight, a.label))
show("extra unset", lambda: a.extra)
a.extra = [1]
show("extra set", lambda: a.extra)
del a.extra
show("extra deleted", lambda: a.extra)
show("raw_x readonly", lambda: setattr(a, "raw_x", 1))
show("weight wrong type", lambda: setattr(a, "weight", "x"))
show("getset", lambda: (a.norm2, a.x, a.y))
a.x = 5
show("getset set", lambda: (a.x, a.norm2))
show("getset readonly", lambda: setattr(a, "norm2", 0))
show("getset delete", lambda: delattr(a, "x"))
show("dot", lambda: a.dot(b))
show("dot bad", lambda: a.dot(1))
show("call_slots", lambda: m.call_slots(Vec(1, 2), Vec(3, 4)))
print(Vec.__doc__)
print(Vec.__text_signature__, Vec.__name__, Vec.__module__, Vec.__qualname__)
print(sorted(k for k in Vec.__dict__ if not k.startswith("__")))
print(Vec.x.__doc__, Vec.weight.__doc__, type(Vec.x).__name__, type(Vec.weight).__name__)
print([cls.__name__ for cls in Vec.__mro__])
print(type(Vec.__add__).__name__, Vec.__add__.__name__, Vec.__len__(a), Vec.__getitem__(a, 0))
