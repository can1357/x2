# tier: 7
# features: program, classes, operators, comprehensions
# expect: stdout
class Matrix:
    def __init__(self, rows):
        self.rows = [list(row) for row in rows]
        self.shape = (len(rows), len(rows[0]) if rows else 0)
        if any(len(row) != self.shape[1] for row in rows):
            raise ValueError('ragged')

    def __add__(self, other):
        if not isinstance(other, Matrix):
            return NotImplemented
        if self.shape != other.shape:
            raise ValueError('shape')
        return Matrix([[a + b for a, b in zip(x, y)]
                       for x, y in zip(self.rows, other.rows)])

    def __mul__(self, scalar):
        return Matrix([[scalar * x for x in row] for row in self.rows])

    __rmul__ = __mul__

    def __matmul__(self, other):
        if self.shape[1] != other.shape[0]:
            raise ValueError('shape')
        return Matrix([[sum(a * b for a, b in zip(row, col))
                        for col in zip(*other.rows)] for row in self.rows])

    @property
    def T(self):
        return Matrix(list(zip(*self.rows)))

    def __getitem__(self, index):
        row, col = index
        return self.rows[row][col]

    def __repr__(self):
        return 'Matrix(' + repr(self.rows) + ')'

a = Matrix([[1, -2], [3, 4]])
b = Matrix([[0, 5], [6, 7]])
print(a + b, 2 * a, a * -1)
print(a @ b, b @ a, a.T)
print(a[-1, -1], (a @ Matrix([[1], [2]])).shape)
print(Matrix([]), Matrix([[]]).shape)
rows = [[1, 2]]
c = Matrix(rows)
rows[0][0] = 99
print('copied', c)
for action in (lambda: a + Matrix([[1]]), lambda: a @ Matrix([[1]]),
               lambda: Matrix([[1], [2, 3]]), lambda: a + 1):
    try:
        action()
    except (ValueError, TypeError) as error:
        print(type(error).__name__)
