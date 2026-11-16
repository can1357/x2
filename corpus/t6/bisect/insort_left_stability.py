# tier: 6
# features: bisect
# expect: stdout
from bisect import insort_left
a = [(1, 'old'), (2, 'end')]
insort_left(a, (1, 'new'), key=lambda x: x[0])
print(a)
