# tier: 1
# features: builtins_core, dict
# expect: stdout
print(dict([('a', 1), ('b', 2), ('a', 3)]))
print(dict({'a': 1}, a=4, b=2))
