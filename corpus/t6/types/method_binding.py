# tier: 6
# features: types
# expect: stdout
from types import MethodType
class C:
    def __init__(self, n): self.n = n
def f(self, x): return self.n + x
c = C(7)
m = MethodType(f, c)
print(m(2), m.__self__ is c, m.__func__ is f, isinstance(m, MethodType))
