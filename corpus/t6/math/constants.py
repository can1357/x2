# tier: 6
# features: math, math, constants, print, format, isinf, isnan, isfinite
# expect: stdout
import math
print(format(math.pi, ".12f"), format(math.e, ".12f"), format(math.tau, ".12f"))
print(math.isinf(math.inf), math.isnan(math.nan), math.isfinite(math.nan))
