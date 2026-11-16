# tier: 6
# features: list_methods, list, insert
# expect: stdout
x = [1, 2]
x.insert(-99, 0)
x.insert(99, 3)
x.insert(-1, 9)
print(x)
