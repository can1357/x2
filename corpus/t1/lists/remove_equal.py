# tier: 1
# features: lists, list
# expect: stdout
a = [1, True, 1.0, 2]
a.remove(True)
print(a)
print(a.pop(-2), a)
a.clear()
print(a)
