# tier: 6
# features: copy
# expect: stdout
from copy import copy
a = [[1], [2]]
b = copy(a)
b[0].append(3)
b.append([4])
print(a, b, a is b, a[0] is b[0])
