# tier: 6
# features: math, math, geometry, print, hypot, dist, type
# expect: stdout
import math
print(math.hypot(), math.hypot(3, 4), math.hypot(2, 3, 6))
print(math.dist([0, 0], [3, 4]), math.dist([], []))
try:
    math.dist([1], [1, 2])
except ValueError as e:
    print(type(e).__name__)
