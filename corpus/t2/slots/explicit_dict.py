# tier: 2
# features: slots
# expect: stdout
class C: __slots__ = ('x', '__dict__')
c = C(); c.x = 1; c.y = 2
print(c.x, vars(c))
c.__dict__['x'] = 9; print(c.x, vars(c))
