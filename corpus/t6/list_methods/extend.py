# tier: 6
# features: list_methods, list, extend
# expect: stdout
x = [1, 2]
x.extend(x)
print(x)
x.extend(iter([3, 4]))
print(x)
