# tier: 1
# features: floats, repr, round
# expect: stdout
for x in [0.1 + 0.2, 1e16, 1e-5, 123456789012345680.0, 2.5, -0.0, 1e22, 5e-324, 1.7976931348623157e308]:
    print(repr(x), str(x), round(x), round(x, 2), f"{x:.3g}", f"{x:e}")
for x, n in [(2.675, 2), (0.5, 0), (1.5, 0), (-2.5, 0), (1234.5, -2), (12345.0, -10)]:
    print(x, n, round(x, n))
try:
    round(float("inf"))
except OverflowError as error:
    print("OverflowError:", error)
try:
    round(float("nan"))
except ValueError as error:
    print("ValueError:", error)
print(round(float("inf"), 2), (0.1).as_integer_ratio(), float.fromhex("0x1.8p1"), (3.0).hex())
