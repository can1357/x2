# tier: 6
# features: math, math, remainders, print, copysign, fabs, fmod, remainder
# expect: stdout
import math
for x, y in [(7.0, 2.0), (5.0, 2.0), (-5.0, 2.0), (5.0, -2.0)]:
    print(math.fmod(x, y), math.remainder(x, y))
print(math.copysign(1, -0.0), math.fabs(-2.5))
