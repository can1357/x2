# tier: 2
# features: basics
# expect: stdout
class C:
    def f(self): return self.n
class Other: n = 8
print(C.f(Other()))
