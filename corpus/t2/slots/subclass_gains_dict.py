# tier: 2
# features: slots
# expect: stdout
class A: __slots__ = ('x',)
class B(A): pass
b = B(); b.x = 1; b.extra = 2
print(b.x, vars(b))
