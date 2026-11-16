# tier: 1
# features: builtins_core, reversed
# expect: stdout
a = [1, 2, 3]
r = reversed(a)
a[2] = 9
print(list(r))
print(list(reversed(range(5, -2, -2))))
