# tier: 1
# features: lists, list
# expect: stdout
a = [0, 1, 0, 1]
print(a.count(False), a.index(True), a.index(1, -2))
print(1.0 in a, [] in a)
