# tier: 5
# features: match, patterns
# expect: stdout
class D(dict):
 def __missing__(self, key):
  print('missing', key)
  return 9
match D(other=1):
 case {'absent': value}: print(value)
 case _: print('no match')
