import sys

sys.path.insert(0, sys.argv[1])
import t_subclass as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


class Plain(m.Base):
    pass


class Override(m.Base):
    def __init__(self, count, tag):
        super().__init__(count=count * 10)
        self.tag = tag

    def kind(self):
        return "override/" + self.tag

    def __len__(self):
        return 1000 + super().__len__()

    def __add__(self, other):
        return ("Override.__add__", super().__add__(other))

    def __repr__(self):
        return "Override(" + super().__repr__() + ")"


class WithSlots(m.Base):
    __slots__ = ("a", "b")


show("base", lambda: m.probe(m.Base(3)))
show("plain", lambda: m.probe(Plain(2)))
o = Override(4, "t")
show("override", lambda: m.probe(o))
show("override attrs", lambda: (o.tag, o.count, o.__dict__))
show("type slot len", lambda: (m.type_slot_len(m.Base(5)), m.type_slot_len(o), m.type_slot_len([1, 2])))
w = WithSlots()
w.a = 1
show("slots", lambda: (w.a, w.count, hasattr(w, "__dict__")))
show("slots missing", lambda: w.b)
show("slots bad", lambda: setattr(w, "c", 1))
show("mro", lambda: [k.__name__ for k in Override.__mro__])
show("isinstance", lambda: (isinstance(o, m.Base), issubclass(Override, m.Base)))
show("init bad", lambda: Plain("x"))
show("subclass of str and Base", lambda: type("Bad", (str, m.Base), {}))


class PyBase:
    def __init__(self, value=0):
        self.value = value

    def kind(self):
        return "python base"

    def show(self):
        return f"{type(self).__name__}({self.value}, {self.kind()})"


Made = m.make_class_with_type(PyBase)
show("made", lambda: (Made.__name__, Made.kind_attr, Made(3).show(), [k.__name__ for k in Made.__mro__]))
FromSpec = m.make_class_from_spec(PyBase)
show("from spec", lambda: (FromSpec.__name__, FromSpec.__module__, FromSpec(4).show()))
show("from spec mro", lambda: [k.__name__ for k in FromSpec.__mro__])
show("from spec on C base", lambda: m.make_class_from_spec(m.Base)(2).describe())
show("from spec on tuple", lambda: m.make_class_from_spec((PyBase, m.Base)))


class Deeper(FromSpec):
    def kind(self):
        return "deeper/" + super().kind()


show("deeper", lambda: Deeper(5).show())
