# tier: 6
# features: copy
# expect: stdout
from copy import deepcopy
x = []
a = [x, x]
b = deepcopy(a)
print(b[0] is b[1], b[0] is x)
b[0].append(7)
print(a, b)
