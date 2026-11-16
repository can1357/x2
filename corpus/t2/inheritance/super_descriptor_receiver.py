# tier: 2
# features: inheritance, mro, super
# expect: stdout
class D:
    def __get__(self, obj, owner): return owner.__name__, type(obj).__name__
class A: x = D()
class B(A):
    def f(self): return super().x
print(B().f())
