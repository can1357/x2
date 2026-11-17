# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# Recursion through `yield from` on fresh generators in hot loops (nqueens): each level's
# loop, the delegation to a fresh child, the child's return and the yields up the chain.


def solutions(n, row, columns, rising, falling):
    if row == n:
        yield 1
        return
    for col in range(n):
        up, down = row + col, row - col
        if col not in columns and up not in rising and down not in falling:
            columns.add(col)
            rising.add(up)
            falling.add(down)
            yield from solutions(n, row + 1, columns, rising, falling)
            columns.remove(col)
            rising.remove(up)
            falling.remove(down)


for size in (4, 5, 6, 7, 8):
    print("queens", size, sum(solutions(size, 0, set(), set(), set())))

total = 0
for _ in range(12):
    total += sum(solutions(8, 0, set(), set(), set()))
print("repeated", total)
