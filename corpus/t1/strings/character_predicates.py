# tier: 1
# features: strings, str
# expect: stdout
for s in ("", "١٢", "²", "¼", "é", "a1", " ", "😀"):
    print(repr(s), s.isdecimal(), s.isdigit(), s.isnumeric(), s.isalpha(), s.isalnum(), s.isspace())
