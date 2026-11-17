# tier: 1
# features: strings, str
# expect: stdout
"""Whitespace split, rsplit and strip over Latin-1 and Unicode whitespace, with fields
crossing 64-character blocks and every maxsplit shape."""


class S(str):
    pass


whitespace = "\t\n\x0b\x0c\r\x1c\x1d\x1e\x1f \x85\xa0"
wide_whitespace = "\u1680\u2000\u2005\u200a\u2028\u2029\u202f\u205f\u3000"
samples = [
    "",
    "   ",
    "a",
    " a ",
    "a b  c   ",
    whitespace.join("abc") + whitespace,
    "\xe9" + whitespace + "\xe8\xa0x\x85",
    wide_whitespace.join(["p", "q\u0101", "r"]),
    "a\u3000b c\u200bd",
    "w" * 63 + " " + "v" * 70 + "\x85" + "u" * 64 + "\xa0",
    " " * 64 + "edge" + " " * 64,
    "x" * 200,
    " ".join(["alpha", "Beta", "\xe9t\xe9", "x"] * 20),
]
for text in samples:
    for maxsplit in (-1, 0, 1, 2, 5):
        print("split", maxsplit, ascii(text.split(None, maxsplit)))
        print("rsplit", maxsplit, ascii(text.rsplit(maxsplit=maxsplit)))
    parts = S(text).split()
    print("subclass", ascii(parts), {type(part).__name__ for part in parts} <= {"str"})
    for part in text.split():
        assert part == eval(ascii(part)) and part.isascii() == all(c < "\x80" for c in part)
    print("strip", ascii(text.strip()), ascii(text.lstrip()), ascii(text.rstrip()))
for text in ["", "a", "ab", "\xe9", "a\u0101"]:
    print(ascii(text.split(maxsplit=0)), ascii(text.rsplit(None, 0)))
