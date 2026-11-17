# tier: 1
# features: builtins, int, errors
# expect: stdout
for args in [(1, 2, 3), ("10", 2), ("z", 36), ("z", 37), (1.5, 10), ("0x10", 0), ("010", 0), ("1_000",),
             (" 12 ",), ("1__0",), ("",), (b"12",), ("12", 1)]:
    try:
        print(args, int(*args))
    except (TypeError, ValueError) as error:
        print(args, type(error).__name__ + ":", error)
try:
    int(x=1)
except TypeError as error:
    print("TypeError:", error)
print(int("0b101", base=0), int("  -0o17", 0))
