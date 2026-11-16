# tier: 5
# features: match, patterns
# expect: stdout
_ = 'unchanged'
match (1, 2):
 case (captured, _): print(captured, _)
print(captured)
