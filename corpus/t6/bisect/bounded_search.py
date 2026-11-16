# tier: 6
# features: bisect
# expect: stdout
from bisect import bisect_left, bisect_right
a = [1, 2, 2, 2, 4]
for f in [bisect_left, bisect_right]:
    print(f(a, 2, 2, 3), f(a, 2, 3, 3))
    try: f(a, 2, -1)
    except Exception as e: print(type(e).__name__)
