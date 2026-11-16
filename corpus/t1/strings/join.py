# tier: 1
# features: strings, str
# expect: stdout
print("😀".join(["a", "é", ""]))
print("-".join("abc"), "x".join([]), "x".join(["one"]))
