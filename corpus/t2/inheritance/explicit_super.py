# tier: 2
# features: inheritance, mro, super
# expect: stdout
class A:
    def f(self): return 'A'
class B(A):
    def f(self): return 'B'
class C(B): pass
c = C()
print(super(C, c).f(), super(B, c).f())
