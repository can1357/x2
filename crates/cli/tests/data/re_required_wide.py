# RUN: %tiers %s
"""`re` searches over UCS-2 and UCS-4 subjects that hold none (or some) of the characters
every match needs, hot enough for the native tier: line-ending and tab normalization of text
with emoji and CJK, `findall`, `sub`, `split`, and folded patterns whose matches include
wider characters (the Kelvin sign, long s)."""

import re

BASE = ["prose with \U0001F680 emoji,\nlong enough", "tab\there \u8a9e", "crlf\r\nline \U0001F600\rend",
        "\u8a9e\u8a9e plain", "\u212aelvin \U0001F600", "\u017fun \u8a9e", "price \u20ac5 \U0001F600", "", "\U0001F600"]
DOCS = BASE + ["\n\n".join(BASE), "\n\n".join(BASE) * 8]
PATTERNS = [re.compile(r"\r\n|\r"), re.compile(r"\t"), re.compile(r"k", re.I), re.compile(r"s", re.I),
            re.compile(r"\d+px"), re.compile(r"\u20ac\d"), re.compile(r"[ \t]+#"), re.compile(r"(?:^|\n)[ \t>]*(?:\$\$|\\\[)")]

seen = {}
for _ in range(200):
    for d, doc in enumerate(DOCS):
        seen["normalize", d] = len(PATTERNS[1].sub("    ", PATTERNS[0].sub("\n", doc)))
        for p, pattern in enumerate(PATTERNS):
            m = pattern.search(doc)
            seen[p, d] = (None if m is None else m.span(), len(pattern.findall(doc)), len(pattern.split(doc)),
                          pattern.search(doc, 3) is not None)
for key, value in sorted(seen.items(), key=str):
    print(key, value)

# STDOUT: ('normalize', 0) 31
# STDOUT: ('normalize', 1) 13
# STDOUT: ('normalize', 10) 856
# STDOUT: ('normalize', 2) 15
# STDOUT: ('normalize', 3) 8
# STDOUT: ('normalize', 4) 8
# STDOUT: ('normalize', 5) 5
# STDOUT: ('normalize', 6) 10
# STDOUT: ('normalize', 7) 0
# STDOUT: ('normalize', 8) 1
# STDOUT: ('normalize', 9) 107
# STDOUT: (0, 0) (None, 0, 1, False)
# STDOUT: (0, 1) (None, 0, 1, False)
# STDOUT: (0, 10) ((49, 51), 16, 17, True)
# STDOUT: (0, 2) ((4, 6), 2, 3, True)
# STDOUT: (0, 3) (None, 0, 1, False)
# STDOUT: (0, 4) (None, 0, 1, False)
# STDOUT: (0, 5) (None, 0, 1, False)
# STDOUT: (0, 6) (None, 0, 1, False)
# STDOUT: (0, 7) (None, 0, 1, False)
# STDOUT: (0, 8) (None, 0, 1, False)
# STDOUT: (0, 9) ((49, 51), 2, 3, True)
# STDOUT: (1, 0) (None, 0, 1, False)
# STDOUT: (1, 1) ((3, 4), 1, 2, True)
# STDOUT: (1, 10) ((36, 37), 8, 9, True)
# STDOUT: (1, 2) (None, 0, 1, False)
# STDOUT: (1, 3) (None, 0, 1, False)
# STDOUT: (1, 4) (None, 0, 1, False)
# STDOUT: (1, 5) (None, 0, 1, False)
# STDOUT: (1, 6) (None, 0, 1, False)
# STDOUT: (1, 7) (None, 0, 1, False)
# STDOUT: (1, 8) (None, 0, 1, False)
# STDOUT: (1, 9) ((36, 37), 1, 2, True)
# STDOUT: (2, 0) (None, 0, 1, False)
# STDOUT: (2, 1) (None, 0, 1, False)
# STDOUT: (2, 10) ((73, 74), 8, 9, True)
# STDOUT: (2, 2) (None, 0, 1, False)
# STDOUT: (2, 3) (None, 0, 1, False)
# STDOUT: (2, 4) ((0, 1), 1, 2, False)
# STDOUT: (2, 5) (None, 0, 1, False)
# STDOUT: (2, 6) (None, 0, 1, False)
# STDOUT: (2, 7) (None, 0, 1, False)
# STDOUT: (2, 8) (None, 0, 1, False)
# STDOUT: (2, 9) ((73, 74), 1, 2, True)
# STDOUT: (3, 0) ((3, 4), 1, 2, True)
# STDOUT: (3, 1) (None, 0, 1, False)
# STDOUT: (3, 10) ((3, 4), 16, 17, True)
# STDOUT: (3, 2) (None, 0, 1, False)
# STDOUT: (3, 3) (None, 0, 1, False)
# STDOUT: (3, 4) (None, 0, 1, False)
# STDOUT: (3, 5) ((0, 1), 1, 2, False)
# STDOUT: (3, 6) (None, 0, 1, False)
# STDOUT: (3, 7) (None, 0, 1, False)
# STDOUT: (3, 8) (None, 0, 1, False)
# STDOUT: (3, 9) ((3, 4), 2, 3, True)
# STDOUT: (4, 0) (None, 0, 1, False)
# STDOUT: (4, 1) (None, 0, 1, False)
# STDOUT: (4, 10) (None, 0, 1, False)
# STDOUT: (4, 2) (None, 0, 1, False)
# STDOUT: (4, 3) (None, 0, 1, False)
# STDOUT: (4, 4) (None, 0, 1, False)
# STDOUT: (4, 5) (None, 0, 1, False)
# STDOUT: (4, 6) (None, 0, 1, False)
# STDOUT: (4, 7) (None, 0, 1, False)
# STDOUT: (4, 8) (None, 0, 1, False)
# STDOUT: (4, 9) (None, 0, 1, False)
# STDOUT: (5, 0) (None, 0, 1, False)
# STDOUT: (5, 1) (None, 0, 1, False)
# STDOUT: (5, 10) ((96, 98), 8, 9, True)
# STDOUT: (5, 2) (None, 0, 1, False)
# STDOUT: (5, 3) (None, 0, 1, False)
# STDOUT: (5, 4) (None, 0, 1, False)
# STDOUT: (5, 5) (None, 0, 1, False)
# STDOUT: (5, 6) ((6, 8), 1, 2, True)
# STDOUT: (5, 7) (None, 0, 1, False)
# STDOUT: (5, 8) (None, 0, 1, False)
# STDOUT: (5, 9) ((96, 98), 1, 2, True)
# STDOUT: (6, 0) (None, 0, 1, False)
# STDOUT: (6, 1) (None, 0, 1, False)
# STDOUT: (6, 10) (None, 0, 1, False)
# STDOUT: (6, 2) (None, 0, 1, False)
# STDOUT: (6, 3) (None, 0, 1, False)
# STDOUT: (6, 4) (None, 0, 1, False)
# STDOUT: (6, 5) (None, 0, 1, False)
# STDOUT: (6, 6) (None, 0, 1, False)
# STDOUT: (6, 7) (None, 0, 1, False)
# STDOUT: (6, 8) (None, 0, 1, False)
# STDOUT: (6, 9) (None, 0, 1, False)
# STDOUT: (7, 0) (None, 0, 1, False)
# STDOUT: (7, 1) (None, 0, 1, False)
# STDOUT: (7, 10) (None, 0, 1, False)
# STDOUT: (7, 2) (None, 0, 1, False)
# STDOUT: (7, 3) (None, 0, 1, False)
# STDOUT: (7, 4) (None, 0, 1, False)
# STDOUT: (7, 5) (None, 0, 1, False)
# STDOUT: (7, 6) (None, 0, 1, False)
# STDOUT: (7, 7) (None, 0, 1, False)
# STDOUT: (7, 8) (None, 0, 1, False)
# STDOUT: (7, 9) (None, 0, 1, False)
