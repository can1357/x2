# tier: 5
# features: match, patterns
# expect: stdout
class Constants:
 value = 3
for x in [3, 4]:
 match x:
  case Constants.value: print('hit')
  case _: print('miss')
