# tier: 6
# features: copy
# expect: stdout
from copy import deepcopy
a = {'x': [1]}
b = deepcopy(a)
b['x'].append(2)
print(a, b, a['x'] is b['x'])
