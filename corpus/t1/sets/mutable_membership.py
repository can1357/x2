# tier: 1
# features: sets, set
# expect: stdout
s = {frozenset([1, 2])}
print({1, 2} in s)
s.remove({1, 2})
print(len(s))
