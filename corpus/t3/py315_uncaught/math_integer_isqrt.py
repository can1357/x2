# tier: 3
# features: py315, math, uncaught
# expect: error: ValueError
# math.integer functions keep the math module's domain errors.
import math.integer
print(math.integer.isqrt(17), math.integer.comb(5, 2))
math.integer.isqrt(-4)
