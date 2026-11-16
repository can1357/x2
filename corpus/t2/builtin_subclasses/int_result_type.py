# tier: 2
# features: builtin_subclasses
# expect: stdout
class C(int): pass
c = C(5)
r = c + 1
print(r, type(r).__name__, isinstance(r, C))
