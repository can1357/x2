# tier: 2
# features: descriptors, descriptor
# expect: stdout
class D:
    def __set_name__(self, owner, name): print('named', name)
    def __get__(self, obj, owner): return 9
class C: pass
C.x = D(); print(C().x)
