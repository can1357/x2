# tier: 2
# features: basics
# expect: stdout
class C: pass
c = C()
print(type(c) is C, c.__class__ is C, type(C) is type)
