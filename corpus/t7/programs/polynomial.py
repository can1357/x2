# tier: 7
# features: program, classes, operators, arithmetic, iteration
# expect: stdout
class Polynomial:
    def __init__(self, coefficients):
        values = list(coefficients)
        while values and values[-1] == 0:
            values.pop()
        self.coefficients = tuple(values)

    def __repr__(self):
        return 'P' + repr(self.coefficients)

    def __add__(self, other):
        if isinstance(other, int):
            other = Polynomial([other])
        if not isinstance(other, Polynomial):
            return NotImplemented
        a, b = self.coefficients, other.coefficients
        return Polynomial((a[i] if i < len(a) else 0) +
                          (b[i] if i < len(b) else 0)
                          for i in range(max(len(a), len(b))))

    __radd__ = __add__

    def __mul__(self, other):
        if isinstance(other, int):
            other = Polynomial([other])
        if not isinstance(other, Polynomial):
            return NotImplemented
        a, b = self.coefficients, other.coefficients
        result = [0] * max(0, len(a) + len(b) - 1)
        for i, x in enumerate(a):
            for j, y in enumerate(b):
                result[i + j] += x * y
        return Polynomial(result)

    __rmul__ = __mul__

    def __call__(self, x):
        result = 0
        for coefficient in reversed(self.coefficients):
            result = result * x + coefficient
        return result

    def derivative(self):
        return Polynomial(i * c for i, c in enumerate(self.coefficients) if i)

p, q = Polynomial([1, -2, 1, 0]), Polynomial([-1, 1])
print('polynomials', p, q, p + q, p * q)
print('scalar', 2 + p, p + -1, 3 * p, p * 0)
print('derivative', p.derivative(), p.derivative().derivative())
for x in (-2, 0, 1, 2**46):
    print(x, p(x), q(x), (p * q)(x) == p(x) * q(x), p.derivative()(x))
print('empty', Polynomial([]), Polynomial([0, 0]), Polynomial([7]).derivative())
try:
    p + 'x'
except TypeError as error:
    print(type(error).__name__)
