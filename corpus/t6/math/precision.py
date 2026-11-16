# tier: 6
# features: math, math, precision, print, fsum, prod, sumprod, isclose
# expect: stdout
import math
print(math.fsum([1e16, 1, -1e16]), math.prod([], start=7), math.prod([2**50, 2**60]))
print(math.sumprod([1, 2, 3], [4, 5, 6]))
print(math.isclose(1, 1+1e-10), math.isclose(0, 1e-10, abs_tol=1e-9))
print(math.isclose(math.inf, math.inf), math.isclose(math.nan, math.nan))
