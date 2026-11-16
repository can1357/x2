# tier: 6
# features: bisect
# expect: stdout
from bisect import insort_left, insort_right
for f in [insort_left, insort_right]:
    a = []
    for x in [0, -1, 2**70, 0]: f(a, x)
    print(a)
