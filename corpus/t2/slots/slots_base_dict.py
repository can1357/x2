# tier: 2
# features: slots
# expect: stdout
class A: pass
class B(A): __slots__ = ('x',)
b = B(); b.x = 1; b.y = 2
print(b.x, vars(b))
