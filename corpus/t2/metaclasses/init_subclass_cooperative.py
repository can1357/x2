# tier: 2
# features: metaclasses, metaclass
# expect: stdout
class A:
    def __init_subclass__(cls, *, a, **kw): print('A', a); super().__init_subclass__(**kw)
class B:
    def __init_subclass__(cls, *, b, **kw): print('B', b); super().__init_subclass__(**kw)
class C(A, B, a=1, b=2): pass
