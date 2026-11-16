# tier: 5
# features: match, patterns
# expect: stdout
for x in [{'a': 1, 'b': 2}, {'b': 2}, {}]:
 match x:
  case {'a': a}: print(a)
  case _: print('miss')
