# tier: 2
# features: inheritance, mro
# expect: stdout
class A:
    def f(self): return 'old'
a = A(); old = a.f
A.f = lambda self: 'new'
print(old(), a.f())
