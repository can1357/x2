# tier: 2
# features: basics
# expect: stdout
class C:
    def __repr__(self): return 'repr'
    def __str__(self): return 'str'
c = C(); print(repr(c), str(c))
