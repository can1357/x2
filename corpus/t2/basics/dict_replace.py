# tier: 2
# features: basics
# expect: stdout
class C: pass
c = C(); c.x = 1
old = vars(c); new = {'y': 2}; c.__dict__ = new
new['z'] = 3
print(vars(c), old, c.__dict__ is new)
print(hasattr(c, 'x'))
