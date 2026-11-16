# tier: 6
# features: math, math, special, print, fma, format
# expect: stdout
import math
for f in [math.erf, math.erfc, math.gamma, math.lgamma]:
    print(f.__name__, format(f(0.5), ".10f"))
print(math.fma(2.0, 3.0, 4.0))
