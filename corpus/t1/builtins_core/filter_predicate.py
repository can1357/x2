# tier: 1
# features: builtins_core, filter
# expect: stdout
print(list(filter(lambda x: x % 2, range(6))))
