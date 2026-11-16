# tier: 2
# features: inheritance, mro, super
# expect: stdout
class A:
    def f(self): return 'A'
class B:
    def f(self): return 'B'
class C(A): pass
c = C(); s = super(C, c)
print(s.f()); C.__bases__ = (B,); print(s.f())
