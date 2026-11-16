# tier: 1
# features: tuples, tuple
# expect: stdout
print((), (1,), tuple("é😀"), tuple([1, 2]))
print((0, *(1, 2), *[], 3))
