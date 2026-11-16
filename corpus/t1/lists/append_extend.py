# tier: 1
# features: lists, list
# expect: stdout
a = [1]
a.append([2, 3])
a.extend("é😀")
print(a)
a.extend(a)
print(a)
