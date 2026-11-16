# tier: 6
# features: bisect
# expect: stdout
from bisect import insort_right, insort
a = [(1, 'old'), (2, 'end')]
insort_right(a, (1, 'new'), key=lambda x: x[0])
insort(a, (1, 'last'), key=lambda x: x[0])
print(a)
