# tier: 6
# features: math, math, powers_logs, print, pow, format, log
# expect: stdout
import math
for f in [math.sqrt, math.cbrt, math.exp, math.exp2, math.expm1, math.log, math.log2, math.log10, math.log1p]:
    print(f.__name__, format(f(2), ".10f"))
print(math.pow(-2, 3), format(math.log(81, 3), ".10f"))
