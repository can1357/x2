# tier: 6
# features: unicodedata, strings
# expect: stdout
samples = ["123", "١٢٣", "½", "²", "Ⅻ", "abc", "ABC", "Ǆ", "ǅ", " \t\u2028", "", "a1", "ß"]
for s in samples:
    print(repr(s), s.isdigit(), s.isdecimal(), s.isnumeric(), s.isalpha(), s.isalnum(),
          s.isupper(), s.islower(), s.istitle(), s.isspace(), s.isidentifier(), s.isprintable())
print(int("١٢٣"), float("٣.٥"), "ǅ".upper(), "ǅ".lower(), "ǆ".title())
