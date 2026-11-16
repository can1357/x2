# tier: 2
# features: attributes, getattr
# expect: stdout
class C:
    def __setattr__(self, name, value): print('hook', name); object.__setattr__(self, name, value)
    @property
    def x(self): return self._x
    @x.setter
    def x(self, value): object.__setattr__(self, '_x', value + 1)
c = C(); c.x = 4; print(c.x)
