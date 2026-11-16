# tier: 1
# features: builtins_core, sorted
# expect: stdout
print(sorted([('b', 1), ('a', 1), ('c', 0)], key=lambda x: x[1]))
print(sorted([('b', 1), ('a', 1), ('c', 0)], key=lambda x: x[1], reverse=True))
