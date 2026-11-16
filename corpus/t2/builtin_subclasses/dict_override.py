# tier: 2
# features: builtin_subclasses
# expect: stdout
class C(dict):
    def get(self, value): return 'override'
c = C({'a': 1})
print(c.get('a'))
print(c if isinstance(c, (list, dict, tuple)) else str(c))
