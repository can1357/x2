# tier: 2
# features: builtin_subclasses
# expect: stdout
class C(tuple):
    def count(self, value): return 99
c = C((1, 2))
print(c.count(1))
print(c if isinstance(c, (list, dict, tuple)) else str(c))
