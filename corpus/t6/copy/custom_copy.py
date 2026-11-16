# tier: 6
# features: copy
# expect: stdout
from copy import copy
class C:
    def __init__(self, x): self.x = x
    def __copy__(self):
        print('copy hook')
        return C(self.x + 1)
a = C(3)
b = copy(a)
print(a.x, b.x, a is b)
