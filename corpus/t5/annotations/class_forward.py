# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
class C:
 x: Later
print('defined')
class Later: pass
print(C.__annotations__['x'] is Later)
