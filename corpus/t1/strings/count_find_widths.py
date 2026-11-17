# tier: 1
# features: strings, str
# expect: stdout
"""count, find, rfind, index and `in` across storage widths, with bounds, empty needles,
needles wider or narrower than the text, and haystacks past 64 characters."""

cases = [
    ("a,b,,c,", ","),
    ("aaa", "aa"),
    ("aaaa", "aa"),
    ("abcabcab", "ab"),
    ("x\xe9y\xe9z", "\xe9"),
    ("xy", "\xe9"),
    ("a\u0101b\u0101", "\u0101"),
    ("a\u0101b\u0101", "b"),
    ("a\u0101b\u0101", "\U00010400"),
    ("a\u0101b\u0101", "\u0101b"),
    ("\U00010400a\U00010400", "a"),
    ("\U00010400a\U00010400", "a\U00010400"),
    ("p\ud800q\ud800", "\ud800"),
    ("-".join(["seg"] * 30), "-"),
    ("<>".join(["seg"] * 30), "<>"),
    ("<>".join(["s\u0101"] * 30), "<>"),
    ("ab" * 50 + "c", "abc"),
]
for text, needle in cases:
    print(ascii(needle), text.count(needle), text.count(needle, 1, -1), text.count(needle, 5))
    print(text.find(needle), text.rfind(needle), text.find(needle, 2), text.rfind(needle, 0, 3))
    print(needle in text, text.find(needle, -4), text.rfind(needle, -40, -1))
    try:
        print(text.index(needle, 1), text.rindex(needle, 0, -1))
    except ValueError as error:
        print("ValueError", error)
print("abc".count(""), "abc".count("", 3), "abc".count("", 4), "abc".count("", -1))
print("\xe9\xe9a".count("\xe9"), "aaa".count("\xe9"), "\u0101a\u0101".count("a"))
print("abc".find(""), "abc".rfind(""), "abc".find("", 4), "abc".rfind("", 1, 2))
print("" in "", "" in "a", "\xe9" in "abc", "\u0101" in "a\xe9", "a" in "\u0101a")
