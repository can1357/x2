# tier: 6
# features: math, math, integer, print, gcd, lcm, isqrt
# expect: stdout
import math
print(math.gcd(), math.gcd(-12, 18, 30), math.gcd(2**100, 2**80))
print(math.lcm(), math.lcm(0, 3), math.lcm(2**70, 3))
print(math.isqrt(2**200-1), math.isqrt(2**200))
