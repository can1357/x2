# tier: 2
# features: descriptors, descriptor
# expect: stdout
class D:
    def __get__(self, obj, owner): return 1
class C: x = D()
c = C(); setattr(c, 'x', 3)
print(c.x, C.x)
