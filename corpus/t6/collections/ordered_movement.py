# tier: 6
# features: collections
# expect: stdout
from collections import OrderedDict
d = OrderedDict(a=1, b=2, c=3)
d.move_to_end('a')
print(list(d.items()))
d.move_to_end('c', last=False)
print(list(d.items()), d.popitem(last=False))
print(list(reversed(d)))
