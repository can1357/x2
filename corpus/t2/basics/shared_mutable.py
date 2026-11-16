# tier: 2
# features: basics
# expect: stdout
class C: values = []
a = C(); b = C(); a.values.append(1)
print(b.values, C.values)
a.values = [2]
print(a.values, b.values)
