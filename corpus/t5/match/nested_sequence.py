# tier: 5
# features: match, patterns
# expect: stdout
for x in [(1, [2, 3]), (1, []), [1, (2, 3)]]:
 match x:
  case [a, [b, c]]: print(a, b, c)
  case _: print('miss')
