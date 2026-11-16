# tier: 5
# features: decorators, decoration_order
# expect: stdout
def deco(fn):
 def wrapped(self, x): return fn(self, x) + self.offset
 return wrapped
class C:
 offset = 7
 @deco
 def method(self, x): return x * 2
print(C().method(3))
