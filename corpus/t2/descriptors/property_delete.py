# tier: 2
# features: descriptors, property
# expect: stdout
class C:
    @property
    def x(self): return self._x
    @x.deleter
    def x(self): del self._x
c = C(); c._x = 4; del c.x
print(hasattr(c, '_x'))
