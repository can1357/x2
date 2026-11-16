# tier: 6
# features: collections
# expect: stdout
from collections import deque
d = deque(range(4))
for n in [1, -2, 0, 1000001]:
    d.rotate(n)
    print(list(d))
e = deque()
e.rotate(-10)
print(list(e))
