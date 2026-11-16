# tier: 5
# features: decorators, decoration_order
# expect: stdout
class C:
 @staticmethod
 def f(x): return x + 1
print(C.f(2), C().f(3))
