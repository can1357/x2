# tier: 2
# features: builtin_subclasses
# expect: stdout
class C(str):
    def upper(self): return 'override'
c = C('ab')
print(c.upper())
print(c if isinstance(c, (list, dict, tuple)) else str(c))
