"""IEEE edge arithmetic with Python floor/modulo, powers, and comparisons."""

from itertools import product
from random import Random

from _support import emit, float_bits, from_bits


rng = Random(0xF10A7)
bits = (
    0x0000000000000000, 0x8000000000000000,
    0x0000000000000001, 0x8000000000000001,
    0x000FFFFFFFFFFFFF, 0x800FFFFFFFFFFFFF,
    0x0010000000000000, 0x8010000000000000,
    0x3FD0000000000000, 0xBFD0000000000000,
    0x3FE0000000000000, 0xBFE0000000000000,
    0x3FF0000000000000, 0xBFF0000000000000,
    0x4000000000000000, 0xC000000000000000,
    0x4340000000000000, 0xC340000000000000,
    0x433FFFFFFFFFFFFF, 0x4340000000000001,
    0x7FEFFFFFFFFFFFFF, 0xFFEFFFFFFFFFFFFF,
    0x7FF0000000000000, 0xFFF0000000000000,
    0x7FF8000000000000, 0xFFF8000000000000,
)
values = [from_bits(value) for value in bits]
values.extend((0.1, -0.1, 0.3, -0.3, 3.0, -3.0, 1e-300, -1e-300, 1e300, -1e300))
operations = (
    "add", "sub", "mul", "truediv", "floordiv", "mod", "divmod", "pow",
    "eq", "ne", "lt", "le", "gt", "ge",
)
pairs = list(product(values, repeat=2))
pairs.extend((from_bits(rng.getrandbits(64)), from_bits(rng.getrandbits(64))) for _ in range(1100))
for left, right in pairs:
    for operation in operations:
        emit(operation, left, right)

# Exact and almost-exact multiples reveal quotient snapping and remainder signs.
for divisor, quotient in product((0.1, -0.1, 0.25, -0.25, 3.0, -3.0, 1e-300, 1e300), range(-12, 13)):
    multiple = divisor * quotient
    raw = float_bits(multiple)
    for dividend in (multiple, from_bits(raw - 1), from_bits(raw + 1)):
        for operation in ("floordiv", "mod", "divmod"):
            emit(operation, dividend, divisor)
for base, exponent in product(
    (-2.0, -1.0, -0.0, 0.0, 0.5, 1.0, 2.0, 1e-300, 1e300),
    (-1e300, -1075.0, -1074.0, -1024.0, -0.5, -1e-300, 0.0, 1e-300, 0.5, 1024.0, 1e300),
):
    emit("pow", base, exponent)
for value in values:
    for operation in ("neg", "abs", "bool"):
        emit(operation, value)
