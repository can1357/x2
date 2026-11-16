# tier: 5
# features: match, patterns
# expect: stdout
for value in [[1, 7], [2, 8], [3, 9]]:
 match value:
  case [1, x] | [2, x]: print(x)
  case _: print('miss')
