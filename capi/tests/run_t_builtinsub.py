import sys

sys.path.insert(0, sys.argv[1])
import t_builtinsub as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


x = m.Measure(2.5, unit=3)
show("measure", lambda: (x, x.unit, float(x), x + 1, x * 2, x == 2.5, hash(x) == hash(2.5)))
show("measure methods", lambda: (x.is_integer(), x.as_integer_ratio(), round(x), int(x), str(x)))
show("measure inspect", lambda: m.inspect(x))
show("float inspect", lambda: m.inspect(1.25))
show("measure default", lambda: m.Measure())
show("measure bad", lambda: m.Measure("x"))
show("unit readonly", lambda: setattr(x, "unit", 1))
show("isinstance", lambda: (isinstance(x, float), type(x).__mro__[1].__name__))
show("format", lambda: (f"{x:.3f}", f"{x}", "%s" % x))


class PyMeasure(m.Measure):
    def __add__(self, other):
        return "PyMeasure.__add__"


p = PyMeasure(1.0)
show("py subclass", lambda: (p, p + 1, 1 + p, p.unit, m.inspect(p)))

pair = m.Pair("a", [1])
show("pair", lambda: (pair, pair[0], pair[1], len(pair), pair.first, pair.swapped()))
show("pair ops", lambda: (pair + ("x",), pair * 2, pair == ("a", [1]), "a" in pair, pair.index("a")))
show("pair inspect", lambda: m.inspect(pair))
show("pair unpack", lambda: (lambda a, b: (a, b))(*pair))
show("pair bad", lambda: m.Pair(1))
show("pair type", lambda: (type(pair).__name__, type(pair.swapped()).__name__, isinstance(pair, tuple)))

d = m.CountingDict(a=1)
d["b"] = 2
d["c"] = 3
del d["a"]
show("dict", lambda: (sorted(d.items()), d.writes(), len(d), d.get("b"), "c" in d))
show("dict inspect", lambda: m.inspect(d))
d.update({"z": 26})
show("update bypasses slot", lambda: (d.writes(), d["z"]))
show("dict missing", lambda: d["nope"])
show("del missing", lambda: d.__delitem__("nope"))
show("dict repr", lambda: repr(m.CountingDict(k=1)))
show("dict copy", lambda: type(d.copy()).__name__)
