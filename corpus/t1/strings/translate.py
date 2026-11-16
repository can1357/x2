# tier: 1
# features: strings, str
# expect: stdout
table = str.maketrans({"a": "xy", "é": None, "😀": "!"})
print("aé😀ba".translate(table))
print("abc".translate(str.maketrans("ab", "XY", "c")))
