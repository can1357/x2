# tier: 6
# features: types, cpython_suite
# expect: stdout
# mappingproxy and SimpleNamespace support only == and != (orderings raise naming the
# proxy/namespace type); mappingproxy compares a copy of a wrapped dict (test_types).
import types
from collections import OrderedDict

def show(thunk):
    try:
        print(repr(thunk()))
    except TypeError as error:
        print("TypeError:", error)

for mapping in (dict, OrderedDict, frozendict):
    a, b = types.MappingProxyType(mapping(a=1)), types.MappingProxyType(mapping(a=2))
    show(lambda: (a == mapping(a=1), mapping(a=1) == a, a == b, a != b))
    show(lambda: a > b)
    show(lambda: a <= mapping(a=1))

class Evil:
    def __eq__(self, other):
        other["leak"] = 1
        return other

backing = {}
leaked = types.MappingProxyType(backing) == Evil()
show(lambda: (type(leaked).__name__, "leak" in leaked, "leak" in backing))
ns1, ns2 = types.SimpleNamespace(a=1), types.SimpleNamespace(a=2)
show(lambda: (ns1 == types.SimpleNamespace(a=1), ns1 != ns2))
show(lambda: ns1 < ns2)

class MyNS(types.SimpleNamespace):
    def __new__(cls, *args, **kwargs):
        return 12345 if created else super().__new__(cls)

created = False
ns = MyNS()
created = True
show(lambda: ns.__replace__())
