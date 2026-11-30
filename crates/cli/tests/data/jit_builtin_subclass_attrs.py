# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
# STDOUT: builtin subclass attrs ok
from collections import OrderedDict


def check(ok, what):
    if not ok:
        raise AssertionError(what)


class D(dict):
    def bump(self, k):
        self[k] = self.get(k, 0) + 1
        return 1


class I(int):
    def twice(self):
        return int(self) * 2


class OD(OrderedDict):
    pass


class L(list):
    def head(self):
        return self[0]


class S(str):
    def size(self):
        return len(self)


class T(tuple):
    def last(self):
        return self[-1]


def methods(n, d, i, od):
    """Method loads on dict, int and OrderedDict subclass instances, hot in one loop."""
    total = 0
    for k in range(n):
        total += d.bump(k & 7)
        total += i.twice()
        od[k & 3] = k
        od.move_to_end(k & 3, last=False)
        total += od.get(k & 3, 0) - k
    return total


def families(n, items, text, pair):
    """Method loads on list, str and tuple subclass instances, hot in one loop."""
    total = 0
    for k in range(n):
        total += items.head() + text.size() + pair.last()
    return total


d, i, od = D(), I(21), OD()
check(methods(400, d, i, od) == 400 * (1 + 42) and d[3] == 50, "dict/int subclass method loads")
check(families(400, L([5, 6]), S("abcd"), T((1, 9))) == 400 * (5 + 4 + 9), "list/str/tuple method loads")


class Exc(Exception):
    def m(self):
        return 1


def subclasses():
    """One subclass per builtin family, each with a method `m` returning 1, and an instance
    in each representation the compiled code locates differently."""
    out = []
    for base, values in (
        (dict, [{}, {"a": 1}]),
        (int, [0, -5, 2**40, 2**100, -(2**100)]),
        (str, ["", "abc", "caf\xe9", "\u20ac\u20ac", "\U0001f600 x"]),
        (bytes, [b"", b"abcdefghij"]),
        (bytearray, [b"xyz"]),
        (list, [[], [1, 2, 3]]),
        (tuple, [(), (1, 2, 3, 4, 5)]),
        (set, [{1, 2}]),
        (frozenset, [frozenset({3})]),
        (Exception, [None]),
    ):
        cls = type("Sub" + base.__name__, (base,), {"m": lambda self: 1}) if base is not Exception else Exc
        for value in values:
            out.append((cls, (lambda cls=cls, value=value: cls() if value is None else cls(value))))
    return out


def plain(n, obj):
    total = 0
    for k in range(n):
        total += obj.m()
    return total


def patched(n, at, cls, obj):
    """`cls.m` replaced on the class mid-loop: the trace's type guard fails."""
    original = cls.m
    total = 0
    for k in range(n):
        if k == at:
            cls.m = lambda self: 100
        total += obj.m()
    cls.m = original
    return total


def shadowed(n, at, obj):
    """An instance attribute shadowing the method mid-loop: the `__dict__` field guard fails."""
    total = 0
    for k in range(n):
        if k == at:
            obj.m = lambda: 10
        total += obj.m()
    del obj.m
    return total


def materialised(n, obj):
    """A materialised instance `__dict__` without the name: the probe proves it absent."""
    obj.label = "x"
    total = 0
    for k in range(n):
        total += obj.m()
        if k == n // 2:
            obj.m = lambda: 1000
    del obj.m
    del obj.label
    return total


def hooked(n, at, cls, obj):
    """`__getattr__` (consulted only on a miss) changes nothing; `__getattribute__` runs."""
    total = 0
    for k in range(n):
        if k == at:
            cls.__getattr__ = lambda self, name: (lambda *args: 7)
        if k == 2 * at:
            cls.__getattribute__ = lambda self, name: (lambda *args: 5)
        total += obj.m()
    del cls.__getattr__
    del cls.__getattribute__
    return total


for cls, make in subclasses():
    what = "%s(%r)" % (cls.__name__, make())
    check(plain(300, make()) == 300, "plain " + what)
    check(patched(300, 150, cls, make()) == 150 + 150 * 100, "patched " + what)
    check(shadowed(300, 150, make()) == 150 + 150 * 10, "shadowed " + what)
    check(materialised(300, make()) == 151 + 149 * 1000, "materialised " + what)
    check(hooked(300, 100, cls, make()) == 200 + 100 * 5, "hooked " + what)


def slots(n, obj, at):
    """`__slots__` fields of list, dict and set subclass instances, read in place."""
    total = 0
    for k in range(n):
        if k == at:
            obj.x = 10
        total += obj.x + obj.m()
    return total


for base in (list, dict, set):
    cls = type("Slotted" + base.__name__, (base,), {"__slots__": ("x", "y"), "m": lambda self: 1})
    obj = cls()
    obj.x = 2
    check(slots(300, obj, 150) == 150 * 3 + 150 * 11, "slots of a %s subclass" % base.__name__)
    obj = cls()
    try:
        slots(10, obj, 20)
    except AttributeError:
        pass
    else:
        raise AssertionError("an unset slot must raise")

print("builtin subclass attrs ok")
