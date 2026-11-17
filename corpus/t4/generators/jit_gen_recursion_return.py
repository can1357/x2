# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# Recursion through `yield from` whose children return values into the parents' `yield from`
# expressions, driven by `next()` until the outermost generator returns.


def placements(n, row, taken):
    # The returned value of each child reaches the parent's `yield from` expression.
    if row == n:
        yield tuple(taken)
        return 1
    found = 0
    for col in range(n):
        if col not in taken:
            taken.append(col)
            found += yield from placements(n, row + 1, taken)
            taken.pop()
    return found


def drive(n):
    seen = []
    gen = placements(n, 0, [])
    while True:
        try:
            seen.append(next(gen))
        except StopIteration as stop:
            return stop.value, len(seen), seen[:2], seen[-1]


print("placements", drive(5))
for _ in range(30):
    result = drive(5)
print("placements again", result)
