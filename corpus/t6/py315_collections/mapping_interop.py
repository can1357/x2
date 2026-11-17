# tier: 6
# features: py315, collections, frozendict
# expect: stdout
# collections mapping types interoperate with frozendict; UserDict.popitem is LIFO.
from collections import OrderedDict, UserDict, ChainMap, defaultdict
fd = frozendict(b=2, z=26)
od = OrderedDict(a=1, b=1)
print(od | fd, type(od | fd).__name__)
print(fd | od, type(fd | od).__name__)
ud = UserDict(a=1)
print(ud | fd, type(ud | fd).__name__, fd | ud, type(fd | ud).__name__)
dd = defaultdict(int, a=1)
print(dd | fd, type(dd | fd).__name__)
print(ChainMap(fd, {"a": 0})["b"], dict(ChainMap({"b": 0}, fd)))
u = UserDict()
for k in "abc":
    u[k] = k.upper()
print(u.popitem(), u.popitem(), dict(u))
try:
    UserDict().popitem()
except KeyError as exc:
    print("KeyError", exc)
class Fifo(dict):
    def popitem(self):
        key = next(iter(self))
        return key, self.pop(key)
w = UserDict()
w.data = Fifo(x=1, y=2)
print(w.popitem())
print(OrderedDict(fd), UserDict(fd).data)
