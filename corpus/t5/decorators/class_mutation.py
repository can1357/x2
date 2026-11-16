# tier: 5
# features: decorators, decoration_order
# expect: stdout
def deco(cls):
 print(cls.__name__, cls.value)
 cls.value += 1
 return cls
@deco
class C: value = 3
print(C.value)
