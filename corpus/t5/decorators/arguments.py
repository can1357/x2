# tier: 5
# features: decorators, decoration_order
# expect: stdout
def times(n):
 def deco(fn):
  def result(x): return fn(x) * n
  return result
 return deco
@times(3)
def f(x): return x + 1
print(f(4))
