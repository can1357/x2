# RUN: %tiers %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
# STDOUT-FILE: py_class_method_loads.out
# Method calls on a class receiver (`cls.name(...)`), which a LOAD_METHOD site serves
# without the bound method `cls.name` makes: builtin class methods (and their subclasses'
# use), Python classmethods and staticmethods, plain functions and native method
# descriptors, each warm and then invalidated by a class or metaclass change.


def run(label, call, rounds=200):
    results = set()
    for i in range(rounds):
        try:
            results.add(repr(call(i)))
        except Exception as error:
            results.add(f"{type(error).__name__}: {error}")
    print(label, sorted(results))


# Builtin classmethod descriptors.
run("bytes.fromhex", lambda i: bytes.fromhex("6869"))
run("bytearray.fromhex", lambda i: bytearray.fromhex("6869"))
run("dict.fromkeys", lambda i: dict.fromkeys("ab", i % 2))
run("int.from_bytes", lambda i: int.from_bytes(b"\x01\x00", "little"))
run("float.fromhex", lambda i: float.fromhex("0x1p-1"))
run("str.maketrans", lambda i: str.maketrans("a", "b"))


class Hex(bytes):
    pass


run("subclass fromhex", lambda i: type(Hex.fromhex("00")).__name__)


def fromhex_site(cls):
    return cls.fromhex("41")


run("one site, two classes", lambda i: fromhex_site(bytes if i % 2 else Hex))


# A classmethod_descriptor placed in an unrelated class raises at the load.
class Misplaced:
    fromhex = bytes.__dict__["fromhex"]


def misplaced(i):
    args = []
    try:
        return Misplaced.fromhex(args.append(i) or "00")
    finally:
        assert not args, "the load raises before the arguments"


run("misplaced descriptor", misplaced)


# Python classmethods, staticmethods and functions on the class.
class Shapes:
    sides = 4

    @classmethod
    def make(cls, n):
        return (cls.__name__, n)

    @staticmethod
    def area(a, b):
        return a * b

    def plain(x):
        return x + 1


class Squares(Shapes):
    pass


run("classmethod", lambda i: Shapes.make(i % 3))
run("subclass classmethod", lambda i: Squares.make(1))
run("staticmethod", lambda i: Shapes.area(2, 3))
run("function", lambda i: Shapes.plain(1))
run("method descriptor", lambda i: str.upper("ab"))
run("slot wrapper", lambda i: int.__add__(1, 2))


# Rebinding on the class (or a base) invalidates the warm site.
def rebinding(i):
    if i == 100:
        Shapes.make = classmethod(lambda cls, n: ("rebound", n))
    if i == 150:
        Shapes.area = staticmethod(lambda a, b: "static rebound")
    return (Squares.make(0), Squares.area(1, 1))


run("rebinding", rebinding)


# Replacing a wrapper's callable through __init__ shows at the next call.
class Wrapped:
    @classmethod
    def who(cls):
        return "first"


def reinit(i):
    if i == 100:
        Wrapped.__dict__["who"].__init__(lambda cls: "second")
    return Wrapped.who()


run("wrapper reinit", reinit)


# A metaclass attribute: a data descriptor wins over the class's own; a plain one loses.
class Meta(type):
    @property
    def fromhex(cls):
        return lambda text: "meta property"

    def make(cls, n):
        return "meta method"


class WithMeta(bytes, metaclass=Meta):
    @classmethod
    def make(cls, n):
        return "class method"


run("metaclass data descriptor", lambda i: WithMeta.fromhex("00"))
run("metaclass method loses", lambda i: WithMeta.make(1))


# Adding a data descriptor to the metaclass later takes over the warm site.
class LateMeta(type):
    pass


class Late(metaclass=LateMeta):
    @classmethod
    def name(cls):
        return "class"


def late(i):
    if i == 100:
        LateMeta.name = property(lambda cls: lambda: "meta")
    return Late.name()


run("late metaclass descriptor", late)


# Deleting the attribute falls back to the base, then to AttributeError.
class Base:
    @classmethod
    def tag(cls):
        return "base"


class Derived(Base):
    @classmethod
    def tag(cls):
        return "derived"


def deleting(i):
    if i == 100:
        del Derived.tag
    if i == 150:
        del Base.tag
    return Derived.tag()


run("deleting", deleting)
