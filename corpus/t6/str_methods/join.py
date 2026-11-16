# tier: 6
# features: str_methods, str, join
# expect: stdout
print("😀".join(["a", "", "猫"]))
print("-".join(iter(["a", "b"])))
print("x".join([]))
try:
    "-".join(["a", 1])
except TypeError as e:
    print(type(e).__name__)
