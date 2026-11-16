# tier: 1
# features: builtins_core, list
# expect: stdout
a = [1, 2]
b = list(a)
a.append(3)
print(a, b, tuple('é😀'), list(), tuple())
