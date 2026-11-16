# tier: 6
# features: str_methods, str, islower
# expect: stdout
for s in ["", "abc", "Aβ", "١", "²", "Ⅳ", "a_b", " ", "\n", "Hello World", "😀"]:
    print(repr(s), s.islower())
