# tier: 1
# features: py315, unicode, str, int
# expect: stdout
# Unicode 17.0 adds Tolong Siki decimal digits (U+11DE0..U+11DE9).
digits = "".join(chr(0x11DE0 + i) for i in range(10))
print(digits.isdecimal(), digits.isdigit(), digits.isnumeric(), digits.isalnum())
print(int(digits), int(digits[::-1]), int(digits[1:4]) + 1)
print(float(digits[3] + "." + digits[5]))
print(int(digits[7:] + "0"), int(" " + digits[2] + digits[0] + " "))
print(int(digits[1] + digits[0] * 3, 16), int(digits[1] + digits[1], 2))
print(complex(digits[4] + "+" + digits[2] + "j"))
mixed = "1" + digits[2] + "\u0663"
print(int(mixed), mixed.isdecimal())
from decimal import Decimal
from fractions import Fraction
print(Decimal(digits[9] + digits[9]), Fraction(digits[1] + "/" + digits[3]))
print([c.isdigit() for c in "\U00011de0\U00011dea"])
try:
    int("\U00011dea")
except ValueError as exc:
    print("ValueError", ascii(str(exc)))
