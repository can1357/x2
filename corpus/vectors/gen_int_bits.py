"""Integer ordering and bit operations across every representation boundary."""

from itertools import product
from random import Random

from _support import emit, int_boundaries, random_int


rng = Random(0xB175)
boundaries = int_boundaries()
operations = ("eq", "ne", "lt", "le", "gt", "ge", "and", "or", "xor")
pairs = list(product(boundaries, repeat=2))
pairs.extend((random_int(rng), random_int(rng)) for _ in range(1400))
for left, right in pairs:
    for operation in operations:
        emit(operation, left, right)

counts = (-129, -64, -47, -1, 0, 1, 2, 45, 46, 47, 62, 63, 64, 127, 320, 1024)
for value in boundaries + [random_int(rng) for _ in range(100)]:
    emit("invert", value)
    for count in counts:
        emit("lshift", value, count)
        emit("rshift", value, count)
# Right shifts may consume arbitrarily large indices without allocating a bigint.
for value, count in product(boundaries, (-(1 << 100), 1 << 100)):
    emit("rshift", value, count)
for left, right in product((False, True, -1, 0, 1, 2), repeat=2):
    for operation in operations + ("add", "sub", "mul", "floordiv", "mod", "pow"):
        emit(operation, left, right)
for value in (False, True):
    for operation in ("neg", "abs", "bool", "bit_length"):
        emit(operation, value)
