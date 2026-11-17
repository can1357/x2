import gc
import sys

sys.path.insert(0, sys.argv[1])


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


import t_stable_types as m

show("module", lambda: (m.__name__, m.STYLE, m.__file__.endswith("t_stable_types.abi3.so")))
Counter, Vector = m.Counter, m.Vector
show("type", lambda: (Counter.__name__, Counter.__module__, Counter.__doc__, Counter.__qualname__))
c = Counter(5, label="five")
show("counter", lambda: (c, c.value, c.label, c.bump(), c.bump(10), c.value))
c.value = 2
show("set value", lambda: (c.value, repr(c)))
show("set bad", lambda: setattr(c, "value", "x"))
show("del value", lambda: delattr(c, "value"))
show("readonly", lambda: setattr(c, "label", 1))
show("compare", lambda: (Counter(1) == Counter(1), Counter(1) != Counter(2), Counter(1) == 1))
show("bad args", lambda: Counter("x"))


class Sub(Counter):
    def bump(self, by=1):
        return super().bump(by * 2)


s = Sub(1, "sub")
show("subclass", lambda: (s.bump(), s.value, isinstance(s, Counter), m.inspect(s), m.inspect(c)))
show("created", lambda: m.created())

cycle = Counter(0, None)
holder = [cycle]
cycle2 = Counter(0, holder)
holder.append(cycle2)
del cycle, cycle2, holder
gc.collect()

v = Vector(3, 1, 4, 1, 5)
show("vector", lambda: (len(v), list(v), v[2], m.size_of(v), m.size_of(Vector())))
show("vector index", lambda: v[9])
show("size of builtins", lambda: (m.size_of((1, 2)), m.size_of(b"abc"), m.size_of([1, 2, 3, 4])))
items = [1]
items.extend(range(10))
show("size of grown list", lambda: m.size_of(items))
items.append(0)
del items[:3]
show("size after Python changes", lambda: m.size_of(items))
blob = bytearray(b"ab")
show("size of bytearray", lambda: m.size_of(blob))
blob.extend(b"cdef")
show("size of grown bytearray", lambda: m.size_of(blob))
show("vector bad", lambda: Vector(1, "x"))
counters = [Counter(i) for i in range(200)]
show("many", lambda: (sum(x.value for x in counters), m.created()))
del counters
gc.collect()
show("after collect", lambda: (c.value, s.value, len(v)))
