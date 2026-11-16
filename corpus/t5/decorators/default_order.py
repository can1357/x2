# tier: 5
# features: decorators, decoration_order
# expect: stdout
def mark(value):
 print(value)
 return value
def deco(arg):
 print('factory', arg)
 def apply(fn):
  print('apply')
  return fn
 return apply
@deco(mark('decorator'))
def f(x=mark('default')): return x
print(f())
