# tier: 2
# features: metaclasses, metaclass
# expect: stdout
C = type('C', (), {'x': 3, 'f': lambda self: self.x + 1})
c = C(); print(C.__name__, c.f(), C.__bases__ == (object,))
