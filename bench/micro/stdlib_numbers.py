"""Numbers: random, math, decimal, fractions, statistics.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import decimal
import fractions
import math
import random
import statistics

random.seed(12345)


def random_random(n):
    r = random.random
    for i in range(n): r()
    return round(r(), 12)


def random_randint_choice(n):
    ri = random.randint; ch = random.choice; xs = [1, 2, 3, 4, 5]
    for i in range(n // 2): ri(0, 100); ch(xs)
    return ri(0, 100), ch(xs)


def random_shuffle_sample(n):
    xs = list(range(20))
    for i in range(n // 40): random.shuffle(xs); random.sample(xs, 3)
    return xs, random.sample(xs, 3)


def random_uniform_gauss(n):
    u = random.uniform; g = random.gauss
    for i in range(n // 2): u(0, 1); g(0, 1)
    return round(u(0, 1), 9), round(g(0, 1), 9)


def math_funcs(n):
    s = math.sqrt; f = math.floor; h = math.hypot; lg = math.log
    for i in range(n): s(i + 1.0); f(i + 0.5); h(3.0, 4.0); lg(i + 1.0)
    return s(2.0), f(2.5), h(3.0, 4.0), lg(2.0)


def math_gcd_comb_isclose(n):
    for i in range(n // 2): math.gcd(i, 36); math.comb(10, 3); math.isclose(1.0, 1.0000001)
    return math.gcd(n, 36), math.comb(10, 3), math.isclose(1.0, 1.0000001)


def decimal_arith(n):
    a = decimal.Decimal('1.25'); b = decimal.Decimal('3.5')
    for i in range(n // 4): a * b + a
    return str(a * b + a)


def fractions_arith(n):
    a = fractions.Fraction(1, 3); b = fractions.Fraction(2, 7)
    for i in range(n // 20): a * b + a
    return a * b + a


def statistics_mean_stdev(n):
    xs = [1.5, 2.5, 3.5, 4.5, 5.5] * 4
    for i in range(n // 200): statistics.mean(xs); statistics.stdev(xs)
    return statistics.mean(xs), round(statistics.stdev(xs), 12)


KERNELS = (
    (random_random, 520_000),
    (random_randint_choice, 55_000),
    (random_shuffle_sample, 120_000),
    (random_uniform_gauss, 78_000),
    (math_funcs, 86_000),
    (math_gcd_comb_isclose, 260_000),
    (decimal_arith, 220_000),
    (fractions_arith, 310_000),
    (statistics_mean_stdev, 130_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
