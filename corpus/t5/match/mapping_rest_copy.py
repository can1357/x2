# tier: 5
# features: match, patterns
# expect: stdout
data = {'a': 1, 'b': 2}
match data:
 case {'a': a, **rest}:
  rest['c'] = 3
  print(a, rest)
print(data)
