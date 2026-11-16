# tier: 2
# features: inheritance, mro, super
# expect: stdout
class A:
    @classmethod
    def f(cls): return cls.__name__
class B(A):
    @classmethod
    def f(cls): return super().f() + '!'
print(B.f())
