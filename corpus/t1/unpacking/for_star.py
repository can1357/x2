# tier: 1
# features: unpacking, starred
# expect: stdout
for a, *b in [(1,), (2, 3, 4)]:
    print(a, b)
