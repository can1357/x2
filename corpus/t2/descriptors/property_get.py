# tier: 2
# features: descriptors, property
# expect: stdout
class C:
    @property
    def x(self): return self._x * 2
c = C(); c._x = 4
print(c.x, isinstance(C.x, property))
