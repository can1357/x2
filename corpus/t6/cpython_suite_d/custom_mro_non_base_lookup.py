# tier: 6
# features: classes, metaclasses, cpython_suite
# expect: stdout
# A metaclass mro() listing a class that is not a base: changes to that class are seen
# through the derived class and its instances and subclasses (CPython gives such types no
# version tag, gh-127773; test_metaclass).
class Base:
    value = 1
    def method(self):
        return "base"


class Meta(type):
    def mro(cls):
        return (cls, Base, object)


class Weird(metaclass=Meta):
    pass


class Child(Weird):
    pass


w, c = Weird(), Child()
for step in range(3):
    print(step, Weird.value, w.value, Child.value, c.value, w.method(), c.method())
    Base.value = step + 2
    Base.method = (lambda tag: lambda self: tag)(f"v{step}")
del Base.value
print(hasattr(Weird, "value"), hasattr(c, "value"))
print(Weird.__mro__ == (Weird, Base, object), Child.__mro__[:2] == (Child, Weird))
