# tier: 2
# features: descriptors, property
# expect: stdout
class C:
    @property
    def x(self): return self._x
    @x.setter
    def x(self, value): self._x = value + 1
c = C(); c.x = 4; print(c.x, c._x)
