# tier: 1
# features: builtins_core, sum
# expect: stdout
print(sum([], 7), sum([True, False, 3], 10), sum([2**70, -2**70, 1]))
