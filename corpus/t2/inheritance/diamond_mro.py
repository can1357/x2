# tier: 2
# features: inheritance, mro
# expect: stdout
class A: pass
class B(A): pass
class C(A): pass
class D(B, C): pass
print([x.__name__ for x in D.__mro__])
