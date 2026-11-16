# tier: 2
# features: descriptors, descriptor
# expect: stdout
class D:
    def __get__(self, obj, owner): return 'descriptor'
    def __set__(self, obj, value): obj.__dict__['saved'] = value
class C: x = D()
c = C(); c.__dict__['x'] = 'instance'; c.x = 7
print(c.x, c.__dict__)
