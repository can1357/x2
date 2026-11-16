# tier: 2
# features: builtin_subclasses
# expect: stdout
class C(int):
    def __str__(self): return 'custom-int'
c = C(5)
print(str(c))
print(c if isinstance(c, (list, dict, tuple)) else str(c))
