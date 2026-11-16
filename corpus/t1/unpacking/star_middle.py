# tier: 1
# features: unpacking, starred
# expect: stdout
a, *b, c = range(5)
print(a, b, c)
