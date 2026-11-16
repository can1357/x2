# tier: 2
# features: descriptors, descriptor
# expect: stdout
class D:
    def __get__(self, obj, owner): return obj.saved
    def __set__(self, obj, value): obj.saved = value
    def __delete__(self, obj): del obj.saved
class C: x = D()
c = C(); c.x = 4; print(c.x); del c.x
print(vars(c))
