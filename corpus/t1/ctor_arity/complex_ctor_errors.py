# tier: 1
# features: builtins, complex, errors
# expect: stdout
for args in [(1, 2), ("1+2j",), (" 3j ",), ("1 + 2j",), ("j",), (1j, 1j), ("1", 2), (None,), ("nanj",)]:
    try:
        print(args, complex(*args))
    except (TypeError, ValueError) as error:
        print(args, type(error).__name__ + ":", error)
z = complex(3, -4)
print(abs(z), z.conjugate(), z.real, z.imag, z * 1j, z / 2, z ** 2)
try:
    z < z
except TypeError as error:
    print("TypeError:", error)
try:
    1 / complex(0, 0)
except ZeroDivisionError as error:
    print("ZeroDivisionError:", error)
