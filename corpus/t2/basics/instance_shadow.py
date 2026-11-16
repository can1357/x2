# tier: 2
# features: basics
# expect: stdout
class C: x = 1
a = C(); b = C(); a.x = 9
print(a.x, b.x, C.x)
del a.x
print(a.x)
