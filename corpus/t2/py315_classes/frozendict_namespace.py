# tier: 2
# features: py315, frozendict, metaclasses
# expect: stdout
# frozendict as a class namespace: readable, but class bodies cannot assign.
class Meta(type):
    @classmethod
    def __prepare__(mcls, name, bases):
        return frozendict(preset=1)
try:
    class WithBody(metaclass=Meta):
        x = 1
except TypeError as exc:
    print("TypeError", exc)
try:
    class Empty(metaclass=Meta):
        pass
except TypeError as exc:
    print("TypeError", exc)
T = type("T", (), frozendict(x=1, method=lambda self: "m"))
print(T.x, T().method(), type(T.__dict__).__name__)
class Holder:
    defaults = frozendict(color="red", size=3)
    def __init__(self, **overrides):
        self.options = self.defaults | overrides
h = Holder(size=5)
print(h.options, Holder.defaults, type(h.options).__name__)
class Registry(type):
    def __new__(mcls, name, bases, ns):
        cls = super().__new__(mcls, name, bases, ns)
        cls.fields = frozendict({k: v for k, v in ns.items() if not k.startswith("_")})
        return cls
class Model(metaclass=Registry):
    a = 1
    b = "two"
print(Model.fields)
print(hash(Model.fields) == hash(frozendict(a=1, b="two")))
