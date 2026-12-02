# RUN: %tiers %s
"""`re` searches that may begin anywhere over subjects lacking (or holding) the bytes every
match needs, hot enough for the native tier: alternations with assertion arms, case folding,
Latin-1 and wider characters, a class scan, and literals found in short and long subjects."""

import re

PATTERNS = [
    re.compile(r"(?:^|\n)[ \t>]*(?:\$\$|\\\[|\\begin\{)"),
    re.compile(r"\n[ \t]*(?:`{3,}|~{3,})[ \t]*\n?$"),
    re.compile(r"[\\`<\[!*_~\n]"),
    re.compile(r"\\\|"),
    re.compile(r"a(?=\$)"),
    re.compile(r"caf\u00e9", re.I),
    re.compile(r"\u212a", re.I),
    re.compile(r"\u20ac"),
    re.compile(r"needle"),
]
LONG = "-" * 70 + "needle" + "-" * 70
SUBJECTS = ["text $$ x", "\n> \\[", "no math here", "```\n~~~\n", "a\\|b\\|", "CAF\u00c9 k", "", "a$",
            LONG, "needle needle", "\u8a9e $$", "price \u20ac5"]

found = {}
for _ in range(300):
    for i, pattern in enumerate(PATTERNS):
        for j, subject in enumerate(SUBJECTS):
            m = pattern.search(subject)
            found[i, j] = (None if m is None else m.span(), len(pattern.findall(subject)),
                           pattern.search(subject, 3) is not None)
for (i, j), result in sorted(found.items()):
    if result[0] is not None or result[2]:
        print(i, j, result)
print(sum(1 for result in found.values() if result[0] is None))

# STDOUT: 0 1 ((0, 5), 1, False)
# STDOUT: 1 3 ((3, 8), 1, True)
# STDOUT: 2 1 ((0, 1), 3, True)
# STDOUT: 2 3 ((0, 1), 8, True)
# STDOUT: 2 4 ((1, 2), 2, True)
# STDOUT: 3 4 ((1, 3), 2, True)
# STDOUT: 4 7 ((0, 1), 1, False)
# STDOUT: 5 5 ((0, 4), 1, False)
# STDOUT: 6 5 ((5, 6), 1, True)
# STDOUT: 7 11 ((6, 7), 1, True)
# STDOUT: 8 8 ((70, 76), 1, True)
# STDOUT: 8 9 ((0, 6), 2, True)
# STDOUT: 96
