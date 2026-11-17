# tier: 2
# features: py315, frozendict, builtin_subclasses, dunders
# expect: stdout
# Overridable hooks on frozendict subclasses.
class Defaulting(frozendict):
    def __missing__(self, key):
        return f"<{key}>"
d = Defaulting(a=1)
print(d["a"], d["b"], d.get("b"), "b" in d)
class Init(frozendict):
    def __new__(cls, *args, **kwargs):
        print("new", args, sorted(kwargs))
        return super().__new__(cls, *args, **kwargs)
    def __init__(self, *args, **kwargs):
        print("init", len(self))
i = Init({"x": 1}, y=2)
print(i)
class Upper(frozendict):
    def __new__(cls, mapping=()):
        return super().__new__(cls, {k.upper(): v for k, v in dict(mapping).items()})
print(Upper({"ab": 1, "c": 2}), Upper())
class CustomRepr(frozendict):
    def __repr__(self):
        return "CR" + repr(dict(self))
print(CustomRepr(k=1), [CustomRepr()])
class Lookup(frozendict):
    def __getitem__(self, key):
        return super().__getitem__(key.lower())
lk = Lookup(a=1)
print(lk["A"], lk.get("A"), dict(lk))
class NoHash(frozendict):
    __hash__ = None
try:
    hash(NoHash(a=1)) == 0
except TypeError as exc:
    print("TypeError", exc)
class EqAll(frozendict):
    def __eq__(self, other):
        return True
    __hash__ = frozendict.__hash__
print(EqAll(a=1) == 5, EqAll(a=1) != 5, {EqAll(): 1}[EqAll()])
