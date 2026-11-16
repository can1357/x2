# tier: 6
# features: copy
# expect: stdout
from copy import deepcopy
a = {}
a['self'] = a
a['values'] = [1]
b = deepcopy(a)
print(b is a, b['self'] is b, b['values'] is a['values'])
