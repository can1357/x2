# tier: 2
# features: descriptors, descriptor
# expect: stdout
class D:
    def __get__(self, obj, owner): return 'descriptor'
class C: x = D()
c = C(); print(c.x); c.x = 'instance'; print(c.x)
del c.x; print(c.x)
