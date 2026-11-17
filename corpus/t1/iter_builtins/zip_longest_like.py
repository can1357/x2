# tier: 1
# features: zip, itertools
# expect: stdout
from itertools import zip_longest, chain, islice
print(list(zip_longest("ab", "xyz", fillvalue="-")))
print(list(islice(chain("ab", range(3)), 1, 4)))
rows = [(1, 2, 3), (4, 5, 6)]
print(list(zip(*rows)), [list(c) for c in zip(*rows)])
print(dict(zip("abc", range(10))))
transposed = list(map(list, zip(*[[1, 2], [3, 4], [5, 6]])))
print(transposed)
a, b = zip(*[(1, "x"), (2, "y")])
print(a, b)
