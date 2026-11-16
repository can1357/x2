# tier: 6
# features: str_methods, str, isidentifier
# expect: stdout
for s in ["", "abc", "Aβ", "١", "²", "Ⅳ", "a_b", " ", "\n", "Hello World", "😀"]:
    print(repr(s), s.isidentifier())
