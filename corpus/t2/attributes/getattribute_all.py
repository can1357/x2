# tier: 2
# features: attributes, getattr
# expect: stdout
class C:
    x = 1
    def __getattribute__(self, name):
        print('get', name)
        return object.__getattribute__(self, name)
c = C(); c.y = 2; print(c.x, c.y)
