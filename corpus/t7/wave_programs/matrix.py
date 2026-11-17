# tier: 7
# features: programs, dunders, operators, classes
# expect: stdout
"""A small immutable matrix class with arithmetic dunders and Gaussian elimination."""
from fractions import Fraction


class Matrix:
    def __init__(self, rows):
        rows = [list(r) for r in rows]
        if not rows or any(len(r) != len(rows[0]) for r in rows):
            raise ValueError("ragged or empty matrix")
        self._rows = tuple(tuple(r) for r in rows)

    @classmethod
    def identity(cls, n):
        return cls([[1 if i == j else 0 for j in range(n)] for i in range(n)])

    @property
    def shape(self):
        return len(self._rows), len(self._rows[0])

    def __getitem__(self, index):
        i, j = index
        return self._rows[i][j]

    def __iter__(self):
        return iter(self._rows)

    def __eq__(self, other):
        return isinstance(other, Matrix) and self._rows == other._rows

    def __hash__(self):
        return len(self._rows) * 31 + len(self._rows[0])

    def __add__(self, other):
        if not isinstance(other, Matrix):
            return NotImplemented
        if self.shape != other.shape:
            raise ValueError(f"shape mismatch {self.shape} vs {other.shape}")
        return Matrix([[a + b for a, b in zip(r, s)] for r, s in zip(self, other)])

    def __neg__(self):
        return self * -1

    def __sub__(self, other):
        return self + (-other)

    def __mul__(self, scalar):
        if isinstance(scalar, Matrix):
            return NotImplemented
        return Matrix([[a * scalar for a in r] for r in self])

    __rmul__ = __mul__

    def __matmul__(self, other):
        if self.shape[1] != other.shape[0]:
            raise ValueError(f"cannot multiply {self.shape} by {other.shape}")
        cols = list(zip(*other))
        return Matrix([[sum(a * b for a, b in zip(r, c)) for c in cols] for r in self])

    def __pow__(self, n):
        if n < 0:
            return self.inverse() ** -n
        result = Matrix.identity(self.shape[0])
        base = self
        while n:
            if n & 1:
                result = result @ base
            base = base @ base
            n >>= 1
        return result

    def transpose(self):
        return Matrix(zip(*self))

    def inverse(self):
        n, m = self.shape
        if n != m:
            raise ValueError("only square matrices are invertible")
        aug = [[Fraction(x) for x in row] + [Fraction(int(i == j)) for j in range(n)]
               for i, row in enumerate(self)]
        for col in range(n):
            pivot = next((r for r in range(col, n) if aug[r][col] != 0), None)
            if pivot is None:
                raise ZeroDivisionError("matrix is singular")
            aug[col], aug[pivot] = aug[pivot], aug[col]
            factor = aug[col][col]
            aug[col] = [x / factor for x in aug[col]]
            for r in range(n):
                if r != col and aug[r][col] != 0:
                    f = aug[r][col]
                    aug[r] = [a - f * b for a, b in zip(aug[r], aug[col])]
        return Matrix([row[n:] for row in aug])

    def __repr__(self):
        width = max(len(str(x)) for row in self for x in row)
        lines = ["[" + " ".join(f"{str(x):>{width}}" for x in row) + "]" for row in self]
        return "\n".join(lines)


a = Matrix([[2, 1], [7, 4]])
b = Matrix([[1, 0], [3, -1]])
print(a + b, a - b, 3 * a, a @ b, sep="\n--\n")
print(a.inverse(), (a @ a.inverse()) == Matrix.identity(2), sep="\n")
print(a ** 3, a ** -1 == a.inverse(), a ** 0 == Matrix.identity(2), sep="\n")
fib = Matrix([[1, 1], [1, 0]]) ** 30
print(fib[0, 1], Matrix([[1, 2, 3]]).transpose().shape, len({a, Matrix([[2, 1], [7, 4]])}))
for bad in [lambda: a + Matrix([[1]]), lambda: Matrix([[1, 2], [3]]), lambda: Matrix([[1, 2], [2, 4]]).inverse(),
            lambda: a @ Matrix([[1, 2, 3]]), lambda: a * a, lambda: Matrix([[1, 2]]).inverse()]:
    try:
        bad()
    except (ValueError, ZeroDivisionError, TypeError) as error:
        print(type(error).__name__ + ":", error)
