# tier: 2
# features: attributes, getattr
# expect: stdout
class C: pass
c = C()
C.__getattr__ = lambda self, name: name.upper()
print(c.missing)
del C.__getattr__
print(getattr(c, 'missing', 'default'))
