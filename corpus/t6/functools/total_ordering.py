# tier: 6
# features: functools
# expect: stdout
from functools import total_ordering
@total_ordering
class V:
    def __init__(self, n): self.n = n
    def __eq__(self, other):
        return self.n == other.n if isinstance(other, V) else NotImplemented
    def __lt__(self, other):
        return self.n < other.n if isinstance(other, V) else NotImplemented
a, b = V(1), V(2)
print(a < b, a <= b, a > b, a >= b, a <= V(1))
print(a == 1)
try:
    print(a < 1)
except Exception as e:
    print(type(e).__name__)
