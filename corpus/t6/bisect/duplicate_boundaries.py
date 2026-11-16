# tier: 6
# features: bisect
# expect: stdout
import bisect
a = [1, 2, 2, 2, 4]
for x in [0, 2, 3, 5]:
    print(bisect.bisect_left(a, x), bisect.bisect_right(a, x), bisect.bisect(a, x))
