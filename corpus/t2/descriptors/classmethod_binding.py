# tier: 2
# features: descriptors, descriptor
# expect: stdout
class A:
    @classmethod
    def f(cls, x): return cls.__name__, x
class B(A): pass
print(A.f(1), B.f(2), B().f(3))
