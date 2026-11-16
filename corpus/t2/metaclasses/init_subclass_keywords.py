# tier: 2
# features: metaclasses, metaclass
# expect: stdout
class A:
    def __init_subclass__(cls, *, label, **kw):
        print(cls.__name__, label); cls.label = label; super().__init_subclass__(**kw)
class B(A, label='child'): pass
print(B.label)
