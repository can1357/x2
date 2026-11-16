"""Boundary-heavy exact integer arithmetic, powers, and promotion/demotion."""

from itertools import product
from random import Random

from _support import emit, int_boundaries, random_int


rng = Random(0x1A71)
boundaries = int_boundaries()
operations = ("add", "sub", "mul", "truediv", "floordiv", "mod", "divmod")
pairs = list(product(boundaries, repeat=2))
pairs.extend((random_int(rng), random_int(rng)) for _ in range(1700))
# Cancellation and exact divisibility must demote a bigint result, not just promote.
for value in boundaries + [random_int(rng) for _ in range(200)]:
    pairs.extend(((value, -value), (value, value), (value, 1), (value, -1), (value, 0)))
for left, right in pairs:
    for operation in operations:
        emit(operation, left, right)

for value in boundaries + [random_int(rng) for _ in range(400)]:
    for operation in ("neg", "abs", "bool", "bit_length"):
        emit(operation, value)

# Limit nonnegative exponents so no giant allocation dominates generation.
for base in boundaries + list(range(-12, 13)):
    for exponent in (-1075, -1074, -1024, -65, -3, -2, -1, 0, 1, 2, 3, 7, 16):
        emit("pow", base, exponent)
for _ in range(800):
    emit("pow", random_int(rng, 127), rng.randrange(-12, 20))
for base, exponent, modulus in product(
    (-65, -8, -3, -1, 0, 1, 2, 3, 8, 65, (1 << 64) + 1),
    (-17, -3, -1, 0, 1, 2, 17, 64),
    (-97, -8, -1, 0, 1, 8, 97, (1 << 127) - 1),
):
    emit("pow_mod", base, exponent, modulus)
