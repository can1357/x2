# tier: 6
# features: str_methods, str, startswith
# expect: stdout
print("abc".startswith(("", "a"), 4))
print("abc".startswith(("x", "b"), 1, 2))
print("abc".startswith(()))
try:
    print("abc".startswith((1, "abc")))
except TypeError as e:
    print(type(e).__name__)
