# tier: 1
# features: strings, str
# expect: stdout
"""replace with counts, empty old strings, and replacements that narrow or widen the
result's storage; equality, hashing and dict lookup check canonical results."""

cases = [
    ("a,b,,c,", ",", "*"),
    ("aaa", "aa", "b"),
    ("aaaa", "aa", ""),
    ("abc", "", "-"),
    ("", "", "x"),
    ("", "", ""),
    ("ab", "", ""),
    ("ab", "ab", ""),
    ("ab", "zz", "y"),
    ("caf\xe9", "\xe9", "e"),
    ("\xe9\xe9", "\xe9", ""),
    ("\xe9a\xe9", "\xe9", "b"),
    ("\xe9a\xe9", "a", "\u20ac"),
    ("\u0101x\u0101", "\u0101", "a"),
    ("\u0101\xe9", "\u0101", "a"),
    ("\U00010400y", "\U00010400", "\u0101"),
    ("\U00010400y", "\U00010400", "z"),
    ("a\u0101b", "\u0101", "\u0101"),
    ("aXbXc", "X", "\U00010400"),
    ("p\ud800q", "\ud800", "-"),
    ("<>".join(["seg"] * 30), "<>", "\xe9"),
]
for text, old, new in cases:
    for count in (-1, 0, 1, 2):
        result = text.replace(old, new, count)
        same = eval(ascii(result))
        print(ascii(result), len(result), result.isascii(), result == same,
              hash(result) == hash(same), {same: 1}.get(result))
print(ascii("abc".replace("", "\u0101", 2)), ascii("\u0101bc".replace("", "\xe9")))
print(ascii("abab".replace("b", "x", count=1)), ascii("abab".replace("b", "\u0101", count=-1)))
