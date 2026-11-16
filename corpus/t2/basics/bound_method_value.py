# tier: 2
# features: basics
# expect: stdout
class C:
    def f(self, x): return self.n + x
c = C(); c.n = 7
f = c.f
print(f(2), f.__self__ is c, f.__func__ is C.f)
