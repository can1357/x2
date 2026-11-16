# tier: 2
# features: attributes, getattr
# expect: stdout
class C:
    def __setattr__(self, name, value): object.__setattr__(self, name, value * 2)
c = C(); c.x = 3; setattr(c, 'y', 4)
print(vars(c))
