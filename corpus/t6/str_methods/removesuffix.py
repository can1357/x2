# tier: 6
# features: str_methods, str, removesuffix
# expect: stdout
for s in ["ababa", "aba", "", "😀a"]:
    print(repr(s.removesuffix("aba")), repr(s.removesuffix("")))
