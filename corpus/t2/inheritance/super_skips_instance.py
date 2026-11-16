# tier: 2
# features: inheritance, mro, super
# expect: stdout
class A: x = 'base'
class B(A):
    def f(self): return super().x
b = B(); b.x = 'instance'
print(b.x, b.f())
