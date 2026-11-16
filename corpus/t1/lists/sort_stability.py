# tier: 1
# features: lists, list
# expect: stdout
a = [(2, "a"), (1, "b"), (2, "c"), (1, "d")]
a.sort(key=lambda x: x[0])
print(a)
a.sort(key=lambda x: x[0], reverse=True)
print(a)
