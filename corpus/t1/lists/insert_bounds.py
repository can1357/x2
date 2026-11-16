# tier: 1
# features: lists, list
# expect: stdout
a = [1, 2]
a.insert(-100, 0)
a.insert(100, 3)
a.insert(-1, 9)
print(a)
