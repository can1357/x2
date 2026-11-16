# tier: 2
# features: attributes, getattr
# expect: stdout
class C:
    x = 1
    def __getattr__(self, name): return 'missing:' + name
c = C(); print(c.x, c.y, getattr(c, 'z', 'default'))
