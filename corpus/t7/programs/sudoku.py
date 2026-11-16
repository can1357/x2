# tier: 7
# features: program, recursion, backtracking, list
# expect: stdout
def solve(board):
    def candidates(row, col):
        used = board[row] + [board[r][col] for r in range(4)]
        r0, c0 = row // 2 * 2, col // 2 * 2
        used += [board[r][c] for r in range(r0, r0 + 2) for c in range(c0, c0 + 2)]
        return [n for n in range(1, 5) if n not in used]

    choice = None
    for row in range(4):
        for col in range(4):
            if board[row][col] == 0:
                options = candidates(row, col)
                if not options:
                    return False
                if choice is None or len(options) < len(choice[2]):
                    choice = row, col, options
    if choice is None:
        return True
    row, col, options = choice
    for value in options:
        board[row][col] = value
        if solve(board):
            return True
    board[row][col] = 0
    return False

puzzle = [[1, 0, 0, 4], [0, 4, 1, 0], [2, 0, 4, 0], [0, 3, 0, 1]]
board = [row[:] for row in puzzle]
print('solved', solve(board))
for row in board:
    print(row)
print('original', puzzle)
print('rows', [sorted(row) == [1, 2, 3, 4] for row in board])
print('cols', [sorted(col) == [1, 2, 3, 4] for col in zip(*board)])
bad = [[0, 1, 2, 3], [4, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]
snapshot = [row[:] for row in bad]
print('impossible', solve(bad), bad == snapshot)
