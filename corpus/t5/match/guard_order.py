# tier: 5
# features: match, guard
# expect: stdout
def guard(x):
 print('guard', x)
 return x > 2
for value in [[1], [3], []]:
 match value:
  case [x] if guard(x): print('yes', x)
  case [x]: print('fallback', x)
  case _: print('empty')
