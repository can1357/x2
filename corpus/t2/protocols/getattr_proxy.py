# tier: 2
# features: dunders, getattr, setattr, delattr
# expect: stdout
class Proxy:
    def __init__(self, target):
        object.__setattr__(self, "_target", target)
        object.__setattr__(self, "_log", [])
    def __getattr__(self, name):
        self._log.append(("get", name))
        return getattr(self._target, name)
    def __setattr__(self, name, value):
        self._log.append(("set", name))
        setattr(self._target, name, value)
    def __delattr__(self, name):
        self._log.append(("del", name))
        delattr(self._target, name)

class Target:
    pass

t = Target()
p = Proxy(t)
p.x = 1
print(p.x, t.x)
del p.x
try:
    p.x
except AttributeError as error:
    print("AttributeError:", error)
try:
    del p.missing
except AttributeError as error:
    print("AttributeError:", error)
print(p._log)
print(hasattr(p, "x"), getattr(p, "y", "default"))
