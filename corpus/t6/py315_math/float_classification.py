# tier: 6
# features: py315, math
# expect: stdout
# New math functions in 3.15: fmax, fmin, signbit, isnormal, issubnormal.
import math
inf, nan = math.inf, math.nan
print(math.fmax(1.0, 2.0), math.fmax(-1, -2), math.fmax(1.0, nan), math.fmax(nan, 1.0))
print(math.fmin(1.0, 2.0), math.fmin(3, 2), math.fmin(nan, -5.0), math.isnan(math.fmin(nan, nan)))
print(math.fmax(-0.0, 0.0), math.fmax(0.0, -0.0), math.fmin(-0.0, 0.0), math.fmin(0.0, -0.0))
print(math.fmax(inf, 1e308), math.fmin(-inf, -1e308), type(math.fmax(1, 2)).__name__)
print(math.signbit(-0.0), math.signbit(0.0), math.signbit(-1), math.signbit(3))
print(math.signbit(-inf), math.signbit(inf), math.signbit(math.copysign(nan, -1.0)), math.signbit(nan))
print(math.isnormal(1.0), math.isnormal(0.0), math.isnormal(5e-324), math.isnormal(inf), math.isnormal(nan))
print(math.isnormal(2.2250738585072014e-308), math.isnormal(2.225073858507201e-308))
print(math.issubnormal(5e-324), math.issubnormal(2.225073858507201e-308), math.issubnormal(0.0))
print(math.issubnormal(-5e-324), math.issubnormal(1.0), math.issubnormal(inf), math.issubnormal(nan))
print(math.isnormal(2**46), math.signbit(-2**46 - 1), math.fmax(2**46, 2**46 - 1))
def attempt(thunk):
    try:
        print(thunk())
    except (TypeError, OverflowError) as exc:
        print(type(exc).__name__, exc)
attempt(lambda: math.fmax(1))
attempt(lambda: math.fmin(1, 2, 3))
attempt(lambda: math.signbit("a"))
attempt(lambda: math.isnormal(None))
attempt(lambda: math.fmax(10**400, 1))
