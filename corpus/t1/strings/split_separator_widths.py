# tier: 1
# features: strings, str
# expect: stdout
"""Separator split, rsplit and partition with one- and multi-character separators of
every storage width, overlapping separators, and haystacks past 64 characters."""

cases = [
    ("a,b,,c,", ","),
    (",", ","),
    ("abc", ","),
    ("", ","),
    ("aaa", "aa"),
    ("aaaa", "aa"),
    ("abcabcab", "ab"),
    ("x\xe9y\xe9z", "\xe9"),
    ("xy", "\xe9"),
    ("a\u0101b\u0101", "\u0101"),
    ("a\u0101b\u0101", "b"),
    ("a\u0101b\u0101", "\U00010400"),
    ("\U00010400a\U00010400", "a"),
    ("\U00010400a\U00010400", "\U00010400"),
    ("p\ud800q\ud800", "\ud800"),
    ("-".join(["seg"] * 30), "-"),
    ("<>".join(["seg"] * 30), "<>"),
    ("<>".join(["s\u0101"] * 30), "<>"),
    ("aa" * 40 + "a", "aa"),
]
for text, sep in cases:
    for maxsplit in (-1, 0, 1, 3):
        print("split", maxsplit, ascii(text.split(sep, maxsplit)))
        print("rsplit", maxsplit, ascii(text.rsplit(sep, maxsplit)))
    for part in text.split(sep):
        assert part == eval(ascii(part))
    print("partition", ascii(text.partition(sep)), ascii(text.rpartition(sep)))
