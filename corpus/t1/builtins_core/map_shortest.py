# tier: 1
# features: builtins_core, map
# expect: stdout
print(list(map(lambda a, b: a + b, [1, 2], [10])))
