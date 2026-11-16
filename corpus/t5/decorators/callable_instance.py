# tier: 5
# features: decorators, decoration_order
# expect: stdout
class Decorator:
 def __call__(self, fn):
  print(fn.__name__)
  return fn
@Decorator()
def f(): return 8
print(f())
