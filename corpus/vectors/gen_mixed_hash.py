"""Exact mixed numeric comparisons, conversion overflow, and numeric hashes."""

from itertools import product
from random import Random

from _support import emit, float_bits, from_bits, int_boundaries, random_int


rng = Random(0xA11CE)
integers = int_boundaries() + [-(1 << 1024), 1 << 1024]
floats = [float(value) for value in int_boundaries()]
floats.extend((0.0, -0.0, 0.5, -0.5, float("inf"), float("-inf"), float("nan")))
operations = ("eq", "ne", "lt", "le", "gt", "ge", "add", "sub", "mul", "truediv", "floordiv", "mod", "divmod", "pow")
pairs = list(product(integers, floats[::3]))
for _ in range(550):
    integer = random_int(rng, 1024)
    real = rng.choice(floats) if rng.randrange(2) else from_bits(rng.getrandbits(64))
    pairs.append((integer, real))
for integer, real in pairs:
    for left, right in ((integer, real), (real, integer)):
        for operation in operations:
            emit(operation, left, right)

hash_values = [False, True] + integers
for exponent in (0, 1, 30, 46, 53, 61, 62, 63, 64, 127, 255, 1023, 2048):
    for delta in (-2, -1, 0, 1, 2):
        value = (1 << exponent) + delta
        hash_values.extend((value, -value))
hash_values.extend(random_int(rng, 2048) for _ in range(1200))
hash_values.extend(floats)
hash_values.extend(from_bits(rng.getrandbits(64)) for _ in range(1300))
for value in hash_values:
    # NaN hashes depend on object identity, unlike all other numeric hashes.
    if type(value) is float and float_bits(value) & 0x7FFFFFFFFFFFFFFF > 0x7FF0000000000000:
        continue
    emit("hash", value)
for values in ((1, 1.0, True), (0, 0.0, False), (0, -0.0, False)):
    emit("numeric_hash_equal", *values)
