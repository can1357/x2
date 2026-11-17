# tier: 6
# features: py315, fractions
# expect: stdout
# Fraction() prefers as_integer_ratio() over the Rational protocol (3.15).
import numbers
from fractions import Fraction
class Ratio(numbers.Rational):
    def __init__(self, n, d):
        self._n, self._d = n, d
    numerator = property(lambda self: self._n)
    denominator = property(lambda self: self._d)
    def as_integer_ratio(self):
        print("as_integer_ratio called")
        return self._n, self._d
    def __repr__(self):
        return f"Ratio({self._n}, {self._d})"
for name in ("__abs__", "__add__", "__ceil__", "__eq__", "__floor__", "__floordiv__", "__le__", "__lt__",
             "__mod__", "__mul__", "__neg__", "__pos__", "__pow__", "__radd__", "__rfloordiv__", "__rmod__",
             "__rmul__", "__round__", "__rpow__", "__rtruediv__", "__truediv__", "__trunc__"):
    setattr(Ratio, name, lambda self, *a: NotImplemented)
Ratio.__abstractmethods__ = frozenset()
print(Fraction(Ratio(6, 4)))
print(Fraction(Fraction(3, 9)), Fraction(5), Fraction("1/7"), Fraction(0.25))
class OnlyRational(Ratio):
    as_integer_ratio = None
try:
    print(Fraction(OnlyRational(2, 8)))
except TypeError as exc:
    print("TypeError", exc)
try:
    Fraction(object())
except TypeError as exc:
    print("TypeError", exc)
