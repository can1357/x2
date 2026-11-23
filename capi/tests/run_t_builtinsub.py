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

failure = m.Failure(7, "bad thing")
show("failure", lambda: (failure.code, failure.args, str(failure), isinstance(failure, ValueError)))
show("failure type", lambda: (type(failure).__name__, type(failure).__mro__[1].__name__))
show("failure bad", lambda: m.Failure())
try:
    raise m.Failure(3, "raised")
except ValueError as error:
    show("failure raised", lambda: (type(error).__name__, error.code, error.args))


class PyError(m.Error):
    def __init__(self, *args):
        super().__init__(*args)


error = m.Error("x", 1)
show("error", lambda: (error.args, str(error), error.inits, isinstance(error, Exception)))
show("error subclass", lambda: (lambda e: (type(e).__name__, e.args, e.inits))(PyError("y")))
try:
    raise m.Error("raised")
except Exception as caught:
    show("error raised", lambda: (type(caught).__name__, caught.args))


class Holder:
    label = m.static_property(lambda owner: "label of " + owner.__name__)


show("static property", lambda: (Holder.label, Holder().label, type(Holder.__dict__["label"]).__name__))


class PyStamp(m.Stamp):
    def __new__(cls):
        return m.Stamp.__new__(cls, 2001, 2, 3)


stamp = m.Stamp(2000, 1, 2)
show("stamp", lambda: (type(stamp).__name__, stamp.year, stamp.month, stamp.day, stamp.tag))
py_stamp = PyStamp()
show("py stamp", lambda: (type(py_stamp).__name__, py_stamp.year, py_stamp.day, py_stamp.tag,
                         isinstance(py_stamp, __import__("datetime").datetime)))


class PlainSub(m.Plain):
    __slots__ = ()

    def __new__(cls):
        return object.__new__(cls)


show("plain object.__new__", lambda: (type(object.__new__(m.Plain)).__name__, object.__new__(m.Plain).n))
show("plain subclass", lambda: (lambda p: (type(p).__name__, p.n))(PlainSub()))


class OwnedSub(m.Owned):
    __slots__ = ()


def refused(thunk):
    try:
        thunk()
    except TypeError as error:
        return "is not safe" in str(error)
    return "accepted"


show("owned object.__new__", lambda: (refused(lambda: object.__new__(m.Owned)),
                                      refused(lambda: object.__new__(OwnedSub))))


class Tick(m.Tick):
    def __new__(cls, value):
        return m.Tick.__new__(cls, value)


show("tick", lambda: (lambda t: (type(t).__name__, t.year, t.month, t.day, t._year, t._value))(m.Tick(30005)))
show("py tick", lambda: (lambda t: (type(t).__name__, t.year, t.month, t._year, t._value, t.isoformat()))(Tick(56007)))


import gc
import datetime as _dt

ticks = [m.Tick(1000 * i + i % 12) for i in range(40)] + [Tick(2000 + i) for i in range(10)]
gc.collect()
noise = [_dt.datetime(2000 + i % 50, 1 + i % 12, 1, tzinfo=_dt.timezone.utc) for i in range(200)]
noise += [m.Stamp(1990 + i % 30, 1, 1 + i % 28) for i in range(50)]
del noise
gc.collect()
show("tick fields", lambda: (all(t._value == (1000 * i + i % 12 if i < 40 else 2000 + i - 40)
                                 for i, t in enumerate(ticks)),
                             all(t._year == t.year for t in ticks),
                             sorted({type(t).__name__ for t in ticks}),
                             ticks[7] == m.Tick(7007), hash(ticks[7]) == hash(m.Tick(7007))))
before = m.tick_deallocs()
del ticks
gc.collect()
gc.collect()
show("tick deallocs", lambda: m.tick_deallocs() - before >= 50)


class Target:
    pass


class PyTaggedRef(m.TaggedRef):
    def __init__(self, obj, callback=None):
        super().__init__(obj, callback)
        self.extra = "py"


fired = []
target = Target()
plain_ref = m.TaggedRef(target)
callback_ref = m.TaggedRef(target, lambda r: fired.append(type(r).__name__))
py_ref = PyTaggedRef(target, fired.append)
show("tagged ref", lambda: (plain_ref() is target, plain_ref.tag, callback_ref.tag, py_ref.tag,
                            py_ref.extra, plain_ref.__callback__, callable(callback_ref.__callback__),
                            isinstance(py_ref, __import__("weakref").ref)))
show("tagged ref bad", lambda: m.TaggedRef())
del target
gc.collect()
show("tagged ref dead", lambda: (plain_ref(), callback_ref(), py_ref(), len(fired),
                                 "TaggedRef" in fired, any(item is py_ref for item in fired),
                                 plain_ref.tag, py_ref.tag))


def class_survivors(base, make):
    refs = []
    for index in range(3):
        class Sub(base):
            pass
        make(Sub)
        refs.append(weakref.ref(Sub))
        del Sub
    for _ in range(3):
        gc.collect()
    return sum(ref() is not None for ref in refs)


import weakref

holders_before = m.holder_deallocs()
show("classes die", lambda: (
    class_survivors(m.Holder, lambda cls: cls().__setattr__("payload", cls)),
    class_survivors(m.Holder, lambda cls: cls()),
    class_survivors(m.Measure, lambda cls: cls(1.5)),
    class_survivors(m.Plain, lambda cls: cls()),
    class_survivors(m.Tick, lambda cls: cls(3001)),
    class_survivors(m.TaggedRef, lambda cls: cls(m)),
    class_survivors(object, lambda cls: m.inspect(cls())),
    class_survivors(object, lambda cls: m.inspect(cls)),
))
show("holder deallocs", lambda: m.holder_deallocs() - holders_before)


def make_checked_class(count, cyclic):
    class Sub(m.Checked):
        label = "L"

        def describe(self):
            return "described " + type(self).label

    Sub.kept = []
    for _ in range(count):
        item = Sub()
        if cyclic:
            # Garbage in the same cycle as its class.
            item.payload = Sub
            Sub.kept.append(item)
    return weakref.ref(Sub)


seen = []


def checked_hook(obj):
    # Runs inside the C tp_dealloc, as greenlet's kill runs user code.
    seen.append(type(obj).__name__)
    if not cyclic_run:
        # With its class alive: CPython clears a garbage class's dict before deallocating
        # instances in its cycle, so the cyclic run only records the name.
        seen.append((type(obj).label, obj.describe(), isinstance(obj, m.Checked)))
    # Reuses what the collection freed (classes and their namespaces among it).
    [type("Churn%d" % index, (), {"x": [index] * 8})() for index in range(200)]


m.checked_set_hook(checked_hook)
for cyclic_run in (True, False):
    seen.clear()
    checked_before = m.checked_counts()
    class_refs = [make_checked_class(5, cyclic_run) for _ in range(2)]
    for _ in range(4):
        gc.collect()
    show("garbage with class" if cyclic_run else "instances before class",
         lambda: (sum(ref() is not None for ref in class_refs),
                  m.checked_counts()[0] - checked_before[0],
                  m.checked_counts()[1] - checked_before[1],
                  sorted(set(map(str, seen)))))
m.checked_set_hook(None)
