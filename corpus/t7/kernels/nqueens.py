# tier: 7
# features: kernel, generators, recursion, set
# expect: stdout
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


def main():
    total = 0
    for _ in range(2):
        total += sum(solutions(5, 0, set(), set(), set()))
    print(total)


main()
