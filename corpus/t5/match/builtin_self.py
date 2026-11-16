# tier: 5
# features: match, patterns
# expect: stdout
for value in [True, 4, 'é😀', 2.5]:
 match value:
  case int(x): print('int', x, type(x).__name__)
  case str(): print('str', value)
  case _: print('other')
