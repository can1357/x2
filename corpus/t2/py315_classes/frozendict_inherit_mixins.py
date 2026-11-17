# tier: 2
# features: py315, frozendict, builtin_subclasses, mro
# expect: stdout
# frozendict combines with plain mixins but not with dict.
class Describe:
    def describe(self):
        return f"{type(self).__name__} with {len(self)} keys"
class Record(Describe, frozendict):
    def __getattr__(self, name):
        try:
            return self[name]
        except KeyError:
            raise AttributeError(name) from None
r = Record(id=7, name="x")
print(r.describe(), r.id, r.name, r)
try:
    r.missing
except AttributeError as exc:
    print("AttributeError", exc)
print([k.__name__ for k in Record.__mro__])
try:
    class Both(dict, frozendict):
        pass
except TypeError as exc:
    print("TypeError", exc)
try:
    class Both2(frozendict, set):
        pass
except TypeError as exc:
    print("TypeError", exc)
class Ordered(frozendict):
    def __lt__(self, other):
        return sorted(self.items()) < sorted(other.items())
print(sorted([Ordered(b=1), Ordered(a=2), Ordered(a=1)]))
class Typed(frozendict[str, int]):
    pass
print(Typed(n=1), Typed.__orig_bases__)
print(issubclass(Record, frozendict), issubclass(Record, dict))
