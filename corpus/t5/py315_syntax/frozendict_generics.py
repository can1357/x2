# tier: 5
# features: py315, frozendict, type_params
# expect: stdout
# frozendict with PEP 695 generics and type aliases.
type Registry[K, V] = frozendict[K, V]
print(Registry, Registry[str, int], Registry.__value__, Registry.__type_params__)
def invert[K, V](mapping: frozendict[K, V]) -> frozendict[V, K]:
    return frozendict({v: k for k, v in mapping.items()})
print(invert(frozendict(a=1, b=2)), invert.__type_params__)
class Box[T](frozendict):
    def first(self) -> T:
        return next(iter(self.values()))
b = Box(x=1)
print(b, b.first(), Box[int], Box.__type_params__, Box.__mro__[1:])
alias = frozendict[str, list[int]]
print(alias, alias.__origin__ is frozendict, alias(a=[1]))
