# tier: 2
# features: metaclasses, metaclass
# expect: stdout
def deco(cls): return ('replacement', cls.__name__)
@deco
class C: pass
print(C)
