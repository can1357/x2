# tier: 5
# features: match, patterns
# expect: stdout
for x in [[], [1], [1, 2, 3, 4]]:
 match x:
  case [first, *middle, last]: print(first, middle, last)
  case [only]: print('single', only)
  case []: print('empty')
