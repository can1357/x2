# tier: 1
# features: unpacking, starred
# expect: stdout
a, *b, c = [1, 2]
print(a, b, c)
