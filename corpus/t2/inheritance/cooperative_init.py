# tier: 2
# features: inheritance, mro
# expect: stdout
class A:
    def __init__(self, **kw): print('A', kw)
class B(A):
    def __init__(self, x, **kw): print('B', x); super().__init__(**kw)
class C(A):
    def __init__(self, y, **kw): print('C', y); super().__init__(**kw)
class D(B, C): pass
D(x=1, y=2)
