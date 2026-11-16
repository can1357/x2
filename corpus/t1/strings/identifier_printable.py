# tier: 1
# features: strings, str
# expect: stdout
for s in ("", "a_b", "é", "class", "1a", "a\n", " ", "\u200b"):
    print(repr(s), s.isidentifier(), s.isprintable())
