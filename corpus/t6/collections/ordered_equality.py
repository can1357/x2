# tier: 6
# features: collections
# expect: stdout
from collections import OrderedDict
a = OrderedDict([('x', 1), ('y', 2)])
b = OrderedDict(reversed(list(a.items())))
print(a == b, a == dict(b), dict(a) == b)
a['x'] = 8
print(list(a.items()))
