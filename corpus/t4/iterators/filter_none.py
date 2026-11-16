# tier: 4
# features: iterators
# expect: stdout
print(list(filter(None, [0, False, '', [], 1, 'é', [0]])))
