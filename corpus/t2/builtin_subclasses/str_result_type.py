# tier: 2
# features: builtin_subclasses
# expect: stdout
class C(str): pass
c = C('ab')
r = c + 'c'
print(r, type(r).__name__, isinstance(r, C))
