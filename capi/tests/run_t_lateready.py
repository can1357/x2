import sys

sys.path.insert(0, sys.argv[1])
import t_lateready as m

for name in ("early1", "early2", "early3"):
    obj = getattr(m, name)
    print(name, repr(obj), type(obj) is m.Late, isinstance(obj, m.Late), obj.double(), obj(), obj(5))
print(m.listed, type(m.listed[0]).__name__, m.listed[0].double())
print(m.Late.__name__, m.Late.__module__, sorted(k for k in m.Late.__dict__ if not k.startswith("__")))
try:
    m.Late()
except TypeError as error:
    print("TypeError", error)
