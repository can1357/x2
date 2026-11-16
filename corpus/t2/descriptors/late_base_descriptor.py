# tier: 2
# features: descriptors, descriptor
# expect: stdout
class A: pass
class B(A): pass
b = B(); b.x = 'instance'
class D:
    def __get__(self, obj, owner): return 'late'
    def __set__(self, obj, value): print('set', value)
A.x = D(); print(b.x); b.x = 4; print(vars(b))
