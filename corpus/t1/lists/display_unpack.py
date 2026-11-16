# tier: 1
# features: lists, list
# expect: stdout
a = [1, 2]
print([0, *a, *(), *"é😀", 3])
print(list(), list((1, 2)), list("é😀"))
