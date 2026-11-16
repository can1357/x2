# tier: 5
# features: decorators, decoration_order
# expect: stdout
def decorate(label):
 print('evaluate', label)
 def apply(fn):
  print('apply', label)
  def wrapped(): return label + fn()
  return wrapped
 return apply
@decorate('A')
@decorate('B')
def f(): return 'X'
print(f())
