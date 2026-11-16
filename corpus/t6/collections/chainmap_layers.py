# tier: 6
# features: collections
# expect: stdout
from collections import ChainMap
a = {'x': 1, 'a': 2}
b = {'x': 8, 'b': 3}
c = ChainMap(a, b)
print(list(c), dict(c))
c['x'] = 4
print(a, b)
print(dict(c.new_child({'z': 0})), dict(c.parents))
try:
    del c['b']
except Exception as e:
    print(type(e).__name__)
