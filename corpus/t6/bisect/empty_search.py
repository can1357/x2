# tier: 6
# features: bisect
# expect: stdout
from bisect import bisect_left, bisect_right
for f in [bisect_left, bisect_right]:
    print(f([], 2), f([2], 1), f([2], 2), f([2], 3))
