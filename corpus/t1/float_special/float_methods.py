# tier: 1
# features: floats, methods
# expect: stdout
for x in [1.5, -2.0, 0.0, float("inf"), float("nan"), 1e300]:
    try:
        print(x, x.is_integer(), x.as_integer_ratio())
    except (OverflowError, ValueError) as error:
        print(x, x.is_integer(), type(error).__name__ + ":", error)
print(float.fromhex("-0x1.fffffffffffffp+1023"), (1e-320).hex(), (-0.0).hex())
try:
    float.fromhex("0x1p99999")
except OverflowError as error:
    print("OverflowError:", error)
print(int(2.9), int(-2.9), int(1e20), int(-0.0))
try:
    int(float("nan"))
except ValueError as error:
    print("ValueError:", error)
try:
    int(float("-inf"))
except OverflowError as error:
    print("OverflowError:", error)
