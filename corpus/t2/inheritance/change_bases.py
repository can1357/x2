# tier: 2
# features: inheritance, mro
# expect: stdout
class A: x = 'A'
class B: x = 'B'
class C(A): pass
c = C(); print(c.x)
C.__bases__ = (B,)
print(c.x, [x.__name__ for x in C.__mro__])
