# tier: 2
# features: descriptors, descriptor
# expect: stdout
class D:
    def __get__(self, obj, owner): return obj is None, owner.__name__
class A: x = D()
class B(A): pass
print(A.x, B.x, B().x)
