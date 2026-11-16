# tier: 1
# features: builtins_core, range
# expect: stdout
r = range(-3, 5, 2)
print(1 in r, 2 in r, 1.0 in r, True in r)
print(r[-1], list(r[::-1]))
