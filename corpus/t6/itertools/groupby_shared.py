# tier: 6
# features: itertools
# expect: stdout
from itertools import groupby
g = groupby('aabba')
k, values = next(g)
print(k, next(values))
k2, values2 = next(g)
print(k2, list(values2), list(values))
print([(k, list(v)) for k, v in g])
print(list(groupby([])))
