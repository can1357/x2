# tier: 1
# features: builtins_core, enumerate
# expect: stdout
print(list(enumerate(['a', 'b'], -2)))
print(list(enumerate([], 2**70)))
