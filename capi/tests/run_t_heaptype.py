import sys

sys.path.insert(0, sys.argv[1])
import t_heaptype as m

Counter, Bag = m.Counter, m.Bag


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


c = Counter(3, step=2)
print(repr(c), c.value, c.step, c.double, Counter.__doc__, Counter.__text_signature__)
show("iter", lambda: list(Counter(4, 3)))
show("next", lambda: (next(c), next(c)))
show("add", lambda: c + 1)
show("radd", lambda: 1 + c)
show("add str", lambda: c + "s")
show("int/float", lambda: (int(c), float(c)))
show("len/item", lambda: (len(Counter(3, 5)), Counter(3, 5)[2], list(reversed(Counter(3, 5)))))
show("item out of range", lambda: Counter(1)[1])
show("compare", lambda: (Counter(5) == 5, Counter(5) < 6, Counter(5) >= 7, Counter(5) == "x"))
show("hash", lambda: hash(Counter(7)))
show("call", lambda: Counter()(1, k=2))
show("step readonly", lambda: setattr(c, "step", 3))
c.value = 0
show("value set", lambda: c.value)
show("value bad", lambda: setattr(c, "value", None))
show("created method", lambda: c.created())
show("created module", lambda: m.created())
show("created args", lambda: c.created(1))
print(type(Counter).__name__, Counter.__module__, Counter.__qualname__, Counter.__flags__ & (1 << 9) != 0)
show("Counter attrs", lambda: sorted(k for k in Counter.__dict__ if not k.startswith("__")))


class Sub(Counter):
    def __repr__(self):
        return "Sub!" + super().__repr__()

    def __len__(self):
        return 99


s = Sub(2)
show("sub repr", lambda: repr(s))
show("sub len", lambda: len(s))
show("sub add", lambda: s + 1)
show("sub created", lambda: s.created())

b = Bag()
b["x"] = 1
b[2] = "two"
show("bag len", lambda: len(b))
show("bag get", lambda: (b["x"], b[2], b["missing"]))
del b["x"]
show("bag del missing", lambda: b.__delitem__("x"))
show("bag keys", lambda: b.keys())
b.attr = "set"
show("bag dict", lambda: (b.attr, b.__dict__, b.nothing))
show("bag type immutable", lambda: setattr(Bag, "x", 1))
show("bag subclass", lambda: type("B2", (Bag,), {}))
