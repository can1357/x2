# tier: 2
# features: basics
# expect: stdout
class C: pass
c = C(); c.f = lambda x: x + 1
print(c.f(4))
