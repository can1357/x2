# tier: 2
# features: inheritance, mro
# expect: stdout
class A: x = 'A'
class B(A): pass
class C(A): x = 'C'
class D(B, C): pass
print(D.x)
B.x = 'B'
print(D.x)
del B.x
print(D.x)
