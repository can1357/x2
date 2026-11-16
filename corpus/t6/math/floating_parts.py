# tier: 6
# features: math, math, floating_parts, print, frexp, ulp, ldexp, nextafter
# expect: stdout
import math
for x in [0.0, -0.0, 1.5, 2**-1074]:
    m, e = math.frexp(x)
    print(m, e, math.ldexp(m, e))
print(math.ulp(1.0), math.nextafter(1.0, 2.0).hex())
print(math.nextafter(1.0, 2.0, steps=2).hex())
