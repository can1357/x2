"""Leaf declarations of math (ADR 0223): float and integer functions on ints and floats in hot
loops, a raising call inside a trace, and arguments outside the declared kinds."""

import math


def floats(n):
    total = 0.0
    errors = 0
    for i in range(1, n):
        x = i * 0.001
        total += math.exp(-x) + math.log(x) + math.atan2(x, 2) + math.hypot(x, i)
        total += math.log10(i) + math.pow(x, 1.5) + math.copysign(x, -1.0) + math.fmod(i, 7)
        total += math.frexp(x)[1] + math.ldexp(x, 3) + math.erf(x) + math.radians(i)
        if math.isclose(x, 0.5):
            total += 1
        if i % 400 == 0:
            try:
                math.log(-x)
            except ValueError:
                errors += 1
    return round(total, 6), errors


def integers(n):
    total = 0
    for i in range(1, n):
        total += math.gcd(i, 360) + math.lcm(i % 50 + 1, 12) + math.isqrt(i)
        total += math.comb(i % 30, 3) + math.perm(i % 20, 2) + math.factorial(i % 15)
    return total


class Half:
    def __float__(self):
        return 0.5

    def __index__(self):
        return 6


def outside_the_kinds():
    return [
        math.sqrt(Half()),
        math.gcd(Half(), 4),
        math.log(10**400),
        math.floor(True),
        math.factorial(Half()),
        math.ldexp(1.0, -(10**20)),
    ]


print(floats(3000))
print(integers(3000))
print(outside_the_kinds())
