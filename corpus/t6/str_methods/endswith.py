# tier: 6
# features: str_methods, str, endswith
# expect: stdout
print("abc".endswith(("", "a"), 4))
print("abc".endswith(("x", "b"), 1, 2))
print("abc".endswith(()))
try:
    print("abc".endswith((1, "abc")))
except TypeError as e:
    print(type(e).__name__)
