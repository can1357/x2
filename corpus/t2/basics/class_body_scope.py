# tier: 2
# features: basics
# expect: stdout
x = 'global'
class C:
    x = 'class'
    def f(self): return x
print(C.x, C().f())
