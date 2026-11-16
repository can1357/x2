# tier: 5
# features: decorators, decoration_order
# expect: stdout
def decorate(fn):
 print('decorate', fn.__name__)
 def replacement(): return 'replacement'
 return replacement
@decorate
def original(): return 'original'
print(original())
