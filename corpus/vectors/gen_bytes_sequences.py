"""Byte indexing/slicing, ordering, membership, repetition, repr and formatting."""

from itertools import product

from _pools import BINARY
from _support import emit


for value in BINARY:
    emit("repr", value)
    emit("len", value)
    for index in (-(1 << 100), -257, -3, -1, 0, 1, 2, 3, 256, 1 << 100):
        emit("getitem", value, index)
    for count in (-4, -1, 0, 1, 2, 5):
        emit("mul", value, count)
        emit("mul", count, value)
    for item in (-1, 0, 97, 127, 255, 256, b"", b"a", b"\xff", "a"):
        emit("contains", value, item)
for left, right in product(BINARY[::2], repeat=2):
    for operation in ("add", "eq", "ne", "lt", "le", "gt", "ge", "contains"):
        emit(operation, left, right)
endpoints = (None, -(1 << 100), -12, -2, -1, 0, 1, 2, 12, 1 << 100)
steps = (None, -(1 << 100), -3, -1, 0, 1, 2, 3, 1 << 100)
for value, start, stop, step in product(BINARY[::2], endpoints, endpoints, steps):
    emit("slice", value, start, stop, step)
for spec, value in product((b"%s", b"%b", b"%r", b"%a", b"%12s", b"%-12.3s", b"%c", b"%d", b"%#x", b"%08.2f"),
                           BINARY[::3] + (0, 65, 255, 256, -1, 1.25, "é")):
    emit("percent_format", spec, value)
