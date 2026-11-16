# tier: 6
# features: collections
# expect: stdout
from collections import Counter
a = Counter(a=3, b=0, c=-2)
b = Counter(a=1, b=2, d=-1)
for c in [a+b, a-b, a&b, a|b, +a, -a]:
    print(sorted(c.items()))
print(Counter(a=0) == Counter())
print(Counter('bacab').most_common())
