# tier: 6
# features: str_methods, str, translate, maketrans
# expect: stdout
table = str.maketrans({"a": "XY", ord("b"): None, "😀": ord("猫")})
print("ab😀c".translate(table))
print("abc".translate(str.maketrans("ab", "BA", "c")))
try:
    str.maketrans("a", "bc")
except ValueError as e:
    print(type(e).__name__)
