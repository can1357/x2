# tier: 6
# features: str_methods, str, isnumeric
# expect: stdout
for s in ["", "abc", "Aβ", "١", "²", "Ⅳ", "a_b", " ", "\n", "Hello World", "😀"]:
    print(repr(s), s.isnumeric())
