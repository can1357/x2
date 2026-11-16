# tier: 1
# features: builtins_core, set
# expect: stdout
print(sorted(set([1, True, 2, 2, 0, False])))
print(sorted(set('ababa')))
