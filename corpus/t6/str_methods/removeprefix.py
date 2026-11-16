# tier: 6
# features: str_methods, str, removeprefix
# expect: stdout
for s in ["ababa", "aba", "", "😀a"]:
    print(repr(s.removeprefix("aba")), repr(s.removeprefix("")))
