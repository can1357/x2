# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
def f(x: Later) -> Later: return x
print('defined')
class Later: pass
print(f.__annotations__['x'] is Later, f.__annotations__['return'] is Later)
