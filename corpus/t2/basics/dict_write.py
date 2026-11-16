# tier: 2
# features: basics
# expect: stdout
class C: pass
c = C(); c.__dict__['x'] = 7
print(c.x, vars(c))
c.x = 8
print(c.__dict__)
