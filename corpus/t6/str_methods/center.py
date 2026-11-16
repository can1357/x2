# tier: 6
# features: str_methods, str, center
# expect: stdout
for n in [-1, 0, 4, 5, 6]:
    print(repr("猫".center(n, "😀")))
try:
    "a".center(4, "ab")
except TypeError as e:
    print(type(e).__name__)
