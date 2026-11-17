# tier: 1
# features: builtins, float, errors
# expect: stdout
for args in [(1, 2), ("1e500",), ("-inf",), ("nan",), ("1_0.5",), ("0x1p3",), ("",), (" 3.5\n",), ("1.5j",)]:
    try:
        print(args, float(*args))
    except (TypeError, ValueError) as error:
        print(args, type(error).__name__ + ":", error)
for args in [(), (0,), ("",), ([],), (1, 2)]:
    try:
        print(args, bool(*args))
    except TypeError as error:
        print(args, "TypeError:", error)
try:
    float(x=1)
except TypeError as error:
    print("TypeError:", error)
