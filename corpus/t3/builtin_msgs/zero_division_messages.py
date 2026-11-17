# tier: 3
# features: exceptions, arithmetic, messages
# expect: stdout
cases = [lambda: 1 / 0, lambda: 1 // 0, lambda: 1 % 0, lambda: 1.0 / 0, lambda: 1.0 // 0.0,
         lambda: 1 % 0.0, lambda: divmod(1, 0), lambda: divmod(1.0, 0), lambda: 0 ** -1,
         lambda: 0.0 ** -1, lambda: 1j / 0, lambda: pow(0, -2, 5), lambda: (2**100) / 0]
for case in cases:
    try:
        case()
    except (ZeroDivisionError, ValueError) as error:
        print(type(error).__name__ + ":", error)
from fractions import Fraction
from decimal import Decimal, DivisionByZero, InvalidOperation
for case in [lambda: Fraction(1, 0), lambda: Decimal(1) / 0, lambda: Decimal(0) / 0]:
    try:
        case()
    except (ZeroDivisionError, DivisionByZero, InvalidOperation) as error:
        print(type(error).__name__)
