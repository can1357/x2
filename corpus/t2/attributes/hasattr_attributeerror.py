# tier: 2
# features: attributes, getattr
# expect: stdout
class C:
    @property
    def x(self): raise AttributeError('inside')
print(hasattr(C(), 'x'), getattr(C(), 'x', 3))
