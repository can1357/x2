# tier: 6
# features: math, math, rounding, print, ceil, floor, trunc, modf, type
# expect: stdout
import math
for x in [-1.9, -0.0, 1.9]:
    print(math.ceil(x), math.floor(x), math.trunc(x), math.modf(x))
for x in [math.inf, math.nan]:
    try:
        math.floor(x)
    except (ValueError, OverflowError) as e:
        print(type(e).__name__)
