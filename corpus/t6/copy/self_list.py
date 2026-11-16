# tier: 6
# features: copy
# expect: stdout
from copy import copy, deepcopy
a = []
a.append(a)
b, c = copy(a), deepcopy(a)
print(b is a, b[0] is a, c is a, c[0] is c)
