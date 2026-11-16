# tier: 1
# features: unpacking, starred
# expect: stdout
a, *b = range(4)
print(a, b)
