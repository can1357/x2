# tier: 5
# features: match, patterns
# expect: stdout
class Value:
 def __eq__(self, other):
  print('eq', other)
  return other == 3
class C: token = Value()
match 3:
 case C.token: print('matched')
