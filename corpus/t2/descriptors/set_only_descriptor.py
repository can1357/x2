# tier: 2
# features: descriptors, descriptor
# expect: stdout
class D:
    def __set__(self, obj, value): obj.__dict__['x'] = value
class C: x = D()
c = C(); c.x = 5
print(c.x, type(C.x).__name__)
