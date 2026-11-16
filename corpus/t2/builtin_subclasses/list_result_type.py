# tier: 2
# features: builtin_subclasses
# expect: stdout
class C(list): pass
c = C([1, 2])
r = c + [3]
print(r, type(r).__name__, isinstance(r, C))
