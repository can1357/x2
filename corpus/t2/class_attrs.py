# tier: 2
# features: classes, classmethod, staticmethod, attributes
# expect: stdout
class Counter:
    total = 0
    names = []

    def __init__(self, name):
        Counter.total += 1
        self.names.append(name)
        self.name = name

    @classmethod
    def make(cls, name):
        return cls(name.upper())

    @staticmethod
    def describe(n):
        return f"{n} counters"

    def __repr__(self):
        return f"<Counter {self.name}>"


a = Counter("a")
b = Counter.make("b")
print(a, b, Counter.total, Counter.names, a.names is Counter.names)
a.total = 100
print(a.total, b.total, Counter.total, Counter.describe(Counter.total), a.describe(1))


class Sub(Counter):
    total = 50


s = Sub.make("s")
print(type(s).__name__, Sub.total, Counter.total, Counter.names)
print(getattr(a, "name"), getattr(a, "nope", "default"), hasattr(Sub, "make"))
setattr(Counter, "dynamic", lambda self: "dyn " + self.name)
print(s.dynamic(), "dynamic" in Counter.__dict__, "dynamic" in Sub.__dict__)
del a.total
print(a.total)
f = a.__repr__
print(f(), f.__self__ is a, Counter.__repr__(b))
