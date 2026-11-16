# tier: 6
# features: str_methods, str, ljust
# expect: stdout
for n in [-1, 0, 4, 5, 6]:
    print(repr("猫".ljust(n, "😀")))
try:
    "a".ljust(4, "ab")
except TypeError as e:
    print(type(e).__name__)
