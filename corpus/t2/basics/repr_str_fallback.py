# tier: 2
# features: basics
# expect: stdout
class C:
    def __repr__(self): return 'representation'
c = C()
print(repr(c), str(c))
