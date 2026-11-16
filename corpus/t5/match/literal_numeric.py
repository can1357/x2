# tier: 5
# features: match, patterns
# expect: stdout
for x in [0, False, 1.0, True, 2**70]:
 match x:
  case 0: print('zero', type(x).__name__)
  case 1: print('one', type(x).__name__)
  case _: print('other', x)
