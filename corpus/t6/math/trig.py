# tier: 6
# features: math, math, trig, print, format, atan2, degrees, radians
# expect: stdout
import math
for f in [math.sin, math.cos, math.tan, math.asin, math.acos, math.atan, math.sinh, math.cosh, math.tanh, math.asinh, math.acosh, math.atanh]:
    x = 1.5 if f is math.acosh else 0.5
    print(f.__name__, format(f(x), ".10f"))
print(format(math.atan2(-0.0, -1.0), ".10f"))
print(format(math.degrees(math.pi), ".8f"), format(math.radians(180), ".10f"))
