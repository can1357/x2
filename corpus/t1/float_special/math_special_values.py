# tier: 1
# features: floats, math
# expect: stdout
import math
inf, nan = math.inf, math.nan
print(math.fsum([0.1] * 10), sum([0.1] * 10), math.isclose(0.1 * 3, 0.3))
print(math.copysign(1, -0.0), math.fmod(-7, 3), -7 % 3, math.remainder(7, 2))
print(math.floor(-0.5), math.ceil(-0.5), math.trunc(-1.7), round(-0.5), math.hypot(3, 4, 12))
for fn, arg in [(math.sqrt, -1), (math.log, 0), (math.exp, 1000), (math.acos, 2), (math.factorial, -1),
                (math.factorial, 2.0), (math.gamma, 0)]:
    try:
        print(fn.__name__, fn(arg))
    except (ValueError, OverflowError, TypeError) as error:
        print(fn.__name__, type(error).__name__ + ":", error)
print(math.isinf(inf), math.isnan(nan), math.inf - math.inf, inf * 0, math.ldexp(1, -1075), math.frexp(8.0))
