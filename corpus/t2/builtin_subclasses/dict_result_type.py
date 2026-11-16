# tier: 2
# features: builtin_subclasses
# expect: stdout
class C(dict): pass
c = C({'a': 1})
r = c | {'b': 2}
print(r, type(r).__name__, isinstance(r, C))
