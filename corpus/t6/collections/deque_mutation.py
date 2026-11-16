# tier: 6
# features: collections
# expect: stdout
from collections import deque
d = deque([1, 2, 3])
it = iter(d)
print(next(it))
d.append(4)
try:
    next(it)
except Exception as e:
    print(type(e).__name__)
try:
    print(d[4])
except Exception as e:
    print(type(e).__name__)
