# tier: 7
# features: program, generators, recursion, backtracking
# expect: stdout
def queens(n):
    positions = []
    def search():
        row = len(positions)
        if row == n:
            yield tuple(positions)
            return
        for col in range(n):
            if all(col != old and abs(col - old) != row - r
                   for r, old in enumerate(positions)):
                positions.append(col)
                yield from search()
                positions.pop()
    yield from search()

for size in (0, 1, 2, 4, 5):
    solutions = list(queens(size))
    print(size, len(solutions), solutions[:2])
    print('valid', all(len(set(board)) == size and
          all(abs(board[a] - board[b]) != b - a
              for a in range(size) for b in range(a + 1, size))
          for board in solutions))
print('independent', next(queens(4)), list(queens(1)))
