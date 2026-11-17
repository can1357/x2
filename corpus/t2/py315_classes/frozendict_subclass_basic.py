# tier: 2
# features: py315, frozendict, builtin_subclasses
# expect: stdout
# Subclasses of frozendict keep their class in repr and construction.
class Config(frozendict):
    pass
c = Config(a=1, b=2)
print(c, repr(c), type(c).__name__, isinstance(c, frozendict))
print(Config(), Config({"x": 1}), Config([("k", "v")]))
print(Config.fromkeys("ab", 0), type(Config.fromkeys("a")).__name__)
# copy() and '|' return plain frozendicts.
print(type(c.copy()).__name__, c.copy() is c, type(c | {"c": 3}).__name__)
print(type({"z": 0} | c).__name__)
# Equality and hashing match the base class.
print(c == frozendict(a=1, b=2), c == {"b": 2, "a": 1})
print(hash(c) == hash(frozendict(b=2, a=1)))
print(frozendict(c), type(frozendict(c)).__name__, frozendict(c) is c)
print(Config(c) is c, Config(c) == c)
print({c: 1}[frozendict(a=1, b=2)])
# Subclass instances get a __dict__.
c.note = "attached"
print(c.note, vars(c))
class Slotted(frozendict):
    __slots__ = ()
s = Slotted(q=1)
try:
    s.attr = 1
except AttributeError as exc:
    print("AttributeError", exc)
print(Config.__mro__)
