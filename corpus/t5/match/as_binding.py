# tier: 5
# features: match, patterns
# expect: stdout
match [1, 2, 3]:
 case [first, *tail] as whole:
  print(first, tail, whole)
  whole.append(4)
  print(tail, whole)
