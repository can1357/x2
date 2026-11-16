# tier: 6
# features: copy
# expect: stdout
from copy import copy, deepcopy
a = ([1], 2)
b, c = copy(a), deepcopy(a)
print(b is a, c is a, c[0] is a[0])
c[0].append(3)
print(a, c)
