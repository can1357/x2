"""Slice normalization and mutation, lexicographic ordering, and sort stability."""

from itertools import product
from random import Random

from _support import emit


rng = Random(0x51CE)
endpoints = (None, -(1 << 100), -12, -3, -1, 0, 1, 3, 12, 1 << 100)
steps = (None, -(1 << 100), -3, -1, 0, 1, 2, 3, 1 << 100)
lengths = (-(1 << 100), -1, 0, 1, 2, 5, 12, 1 << 100)
for start, stop, step, length in product(endpoints, endpoints, steps, lengths):
    emit("slice_indices", start, stop, step, length)

small_bounds = (None, -8, -2, -1, 0, 1, 2, 8)
small_steps = (None, -3, -1, 0, 1, 2, 3)
for length, start, stop, step in product(range(6), small_bounds, small_bounds, small_steps):
    value = list(range(length))
    emit("slice", value, start, stop, step)
    emit("slice", tuple(value), start, stop, step)
    emit("list_delete", value, start, stop, step)
    # Both matching and mismatching extended assignments are exercised.
    replacement = [10, 11, 12][:rng.randrange(4)]
    emit("list_assign", value, start, stop, step, replacement)
    if step != 0:
        matching = [20 + index for index in range(len(value[slice(start, stop, step)]))]
        emit("list_assign", value, start, stop, step, matching)

sequences = ([], [0], [1], [0, 1], [0, 1, 0], [0, 2], [1, 0], [False], [True], [1.0],
             [1, "a"], [1, "b"], [None], ["é"], ["😀"], [[0]], [[1]], [1 << 100])
for factory in (list, tuple):
    values = [factory(value) for value in sequences]
    for left, right in product(values, repeat=2):
        for operation in ("eq", "ne", "lt", "le", "gt", "ge"):
            emit(operation, left, right)
    for value, count in product(values, (-4, -1, 0, 1, 2, 5, 10)):
        emit("mul", value, count)
        emit("mul", count, value)
# List/tuple equality is false; cross-kind ordering is an error.
for left, right in product(sequences[:8], repeat=2):
    for operation in ("eq", "ne", "lt", "le", "gt", "ge"):
        emit(operation, left, tuple(right))

for length in range(32):
    for _ in range(8):
        pairs = [(rng.randrange(5), index) for index in range(length)]
        emit("sorted_pairs", pairs, False)
        emit("sorted_pairs", pairs, True)
for pairs in ([(1, "z"), (1, "a"), (0, "y"), (1, "b")], [(0, None), (0, "a"), (0, 1)], [(None, 0), (1, 1)]):
    emit("sorted_pairs", pairs, False)
    emit("sorted_pairs", pairs, True)
