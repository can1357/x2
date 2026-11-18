# tier: 2
# features: quickening, staticmethod, classmethod
# expect: stdout


class Base:
    offset = 7

    @staticmethod
    def static(value):
        return value * 2

    @classmethod
    def build(cls, value):
        return (cls.__name__, value + cls.offset)


class Child(Base):
    offset = 1


def use(obj, i):
    return obj.static(i), obj.build(i)


results = [use(Base() if i % 3 else Child(), i) for i in range(60)]
print(results[:3], results[-1])
c = Child()
c.static = lambda value: ("instance", value)
print(use(c, 5))
Base.__dict__["static"].__init__(lambda value: ("reinit", value))
print(use(Base(), 6), use(Child(), 6))
Child.build = classmethod(lambda cls, value: ("new", cls.__name__, value))
print(use(Child(), 7), use(Base(), 7))
Base.static = staticmethod(len)
print([Base().static("abc") for _ in range(20)][-1])
try:
    Base().static(3)
except TypeError as error:
    print("TypeError", error)
