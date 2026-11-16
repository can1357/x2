# tier: 2
# features: inheritance, mro
# expect: stdout
class A:
    def f(self): return ['A']
class B(A):
    def f(self): return super().f() + ['B']
print(B().f())
