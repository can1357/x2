# tier: 1
# features: builtins_core, min
# expect: stdout
a = [('first', 2), ('second', 2)]
print(min(a, key=lambda x: x[1]))
print(max(a, key=lambda x: x[1]))
