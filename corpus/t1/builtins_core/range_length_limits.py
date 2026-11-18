# tier: 1
# features: range, builtins
# expect: stdout
# `range` lengths and items near the 47-bit immediate int limits, with every step sign,
# bools and int subclasses as parts, and the zero-step error.
big = 2 ** 46
cases = [
    (0, 10, 3), (10, 0, -3), (-big, big - 1, 1), (-big, big, 1), (big - 1, -big, -1),
    (-big, big - 1, big - 1), (big - 1, -big, -(big - 1)), (5, 5, 1), (5, 4, 1), (4, 5, -1),
    (-big + 1, big - 1, 7), (0, big - 1, -1), (True, 10, True), (-7, 7, 2), (7, -7, -2),
]
for start, stop, step in cases:
    r = range(start, stop, step)
    items = (r[0], r[-1]) if len(r) else ()
    print(start, stop, step, len(r), items)


class Index(int):
    pass


r = range(Index(2), Index(9), Index(3))
print(len(r), list(r))
try:
    range(1, 5, 0)
except ValueError as error:
    print(error)
