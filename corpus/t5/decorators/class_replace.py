# tier: 5
# features: decorators, decoration_order
# expect: stdout
def deco(cls): return (cls.__name__, cls().value)
@deco
class C: value = 5
print(C)
