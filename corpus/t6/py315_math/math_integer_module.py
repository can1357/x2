# tier: 6
# features: py315, math, math.integer
# expect: stdout
# math.integer (new in 3.15) groups the integer functions of math.
import math
import math.integer
import sys
print(math.integer.__name__, "math.integer" in sys.modules, type(math.integer).__name__)
print(sorted(n for n in dir(math.integer) if not n.startswith("_")))
for name in ("comb", "factorial", "gcd", "isqrt", "lcm", "perm"):
    print(name, getattr(math.integer, name) is getattr(math, name))
from math.integer import gcd, lcm, isqrt, comb, perm, factorial
print(gcd(), gcd(0), gcd(12, 18, 27), gcd(-4, 6), gcd(2**64, 2**46 * 3))
print(lcm(), lcm(0, 5), lcm(4, 6, 10), lcm(-3, 4))
print(isqrt(0), isqrt(15), isqrt(16), isqrt(2**46 - 1), isqrt(2**100), isqrt(True))
print(comb(10, 3), comb(3, 10), comb(10**20, 2), comb(5, 0))
print(perm(5), perm(5, 2), perm(5, 6), perm(0))
print(factorial(0), factorial(20), len(str(factorial(100))))
def attempt(thunk):
    try:
        print(thunk())
    except (TypeError, ValueError) as exc:
        print(type(exc).__name__, exc)
attempt(lambda: factorial(-1))
attempt(lambda: factorial(5.0))
attempt(lambda: isqrt(-1))
attempt(lambda: comb(-1, 2))
attempt(lambda: perm(3, -1))
attempt(lambda: gcd(1.5))
attempt(lambda: lcm("a"))
