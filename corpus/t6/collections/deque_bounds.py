# tier: 6
# features: collections
# expect: stdout
from collections import deque
d = deque([1, 2], maxlen=3)
d.appendleft(0)
d.append(3)
print(list(d), d[0], d[-1])
d.extendleft([4, 5])
print(list(d), d.pop(), d.popleft(), list(d))
print(list(deque([1, 2], maxlen=0)))
