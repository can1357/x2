# tier: 6
# features: math, math, combinatorics, print, factorial, comb, perm, type
# expect: stdout
import math
print(math.factorial(30), math.comb(100, 50), math.perm(30, 20))
print(math.factorial(0), math.comb(2, 3), math.perm(2, 3), math.perm(5))
for f in [math.factorial, math.isqrt]:
    try:
        f(-1)
    except ValueError as e:
        print(type(e).__name__)
