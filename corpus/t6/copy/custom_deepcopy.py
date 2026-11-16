# tier: 6
# features: copy
# expect: stdout
from copy import deepcopy
class D:
    def __deepcopy__(self, memo): return ['replacement']
x = D()
y = deepcopy([x, x])
print(y, y[0] is y[1])
