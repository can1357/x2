# tier: 6
# features: str_methods, str, upper
# expect: stdout
for s in ["", "ßİıſﬃ", "ΣΟΣ Σςσ", "hello WORLD", "they're ǳABC"]:
    print(repr(s.upper()))
