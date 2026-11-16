# tier: 2
# features: inheritance, mro
# expect: stdout
class A: pass
class B(A): pass
b = B()
def f(self): return self.x
A.f = f; b.x = 12
print(b.f())
