# RUN: %tiers %s
"""`re` searches over UCS-2 and UCS-4 subjects with patterns few characters can start, hot
enough for the native tier: a folded URL alternation, markup classes, captures, a
lookbehind, and a backtracking pattern over long runs that must still fall back."""

import re

BASE = ["prose with **bold**, a [link](https://example.com) and \U0001F680 emoji,\nwww.x.org FTP://h",
        "\u212aelvin KEY ke abc ab bc \u8a9e", "\u8a9e\u00e9t\u00e9 [a\U0001F600] www.", "x" * 12 + "y \u8a9e",
        "x" * 12 + "z \u8a9e", ""]
DOCS = BASE + ["\n".join(BASE) * 6]
PATTERNS = [re.compile(r"https?://|ftp://|www\.", re.I), re.compile(r"[\\`<\[!*_~\n]"), re.compile(r"(?<=a)(b)c"),
            re.compile(r"(x+x+)+y"), re.compile(r"k(e)", re.I), re.compile(r"\[([^\]]*)\]"), re.compile("\u00e9t\u00e9")]

seen = {}
for _ in range(100):
    for d, doc in enumerate(DOCS):
        for p, pattern in enumerate(PATTERNS):
            seen[p, d] = ([(m.span(), m.groups()) for m in pattern.finditer(doc)][:12], pattern.search(doc, 7) is not None)
for key, value in sorted(seen.items()):
    print(key, value)

# STDOUT: (0, 0) ([((30, 38), ()), ((64, 68), ()), ((74, 80), ())], True)
# STDOUT: (0, 1) ([], False)
# STDOUT: (0, 2) ([((10, 14), ())], True)
# STDOUT: (0, 3) ([], False)
# STDOUT: (0, 4) ([], False)
# STDOUT: (0, 5) ([], False)
# STDOUT: (0, 6) ([((30, 38), ()), ((64, 68), ()), ((74, 80), ()), ((118, 122), ()), ((185, 193), ()), ((219, 223), ()), ((229, 235), ()), ((273, 277), ()), ((340, 348), ()), ((374, 378), ()), ((384, 390), ()), ((428, 432), ())], True)
# STDOUT: (1, 0) ([((11, 12), ()), ((12, 13), ()), ((17, 18), ()), ((18, 19), ()), ((23, 24), ()), ((63, 64), ())], True)
# STDOUT: (1, 1) ([], False)
# STDOUT: (1, 2) ([((5, 6), ())], False)
# STDOUT: (1, 3) ([], False)
# STDOUT: (1, 4) ([], False)
# STDOUT: (1, 5) ([], False)
# STDOUT: (1, 6) ([((11, 12), ()), ((12, 13), ()), ((17, 18), ()), ((18, 19), ()), ((23, 24), ()), ((63, 64), ()), ((81, 82), ()), ((107, 108), ()), ((113, 114), ()), ((122, 123), ()), ((138, 139), ()), ((154, 155), ())], True)
# STDOUT: (2, 0) ([], False)
# STDOUT: (2, 1) ([((15, 17), ('b',))], True)
# STDOUT: (2, 2) ([], False)
# STDOUT: (2, 3) ([], False)
# STDOUT: (2, 4) ([], False)
# STDOUT: (2, 5) ([], False)
# STDOUT: (2, 6) ([((97, 99), ('b',)), ((252, 254), ('b',)), ((407, 409), ('b',)), ((562, 564), ('b',)), ((717, 719), ('b',)), ((872, 874), ('b',))], True)
# STDOUT: (3, 0) ([], False)
# STDOUT: (3, 1) ([], False)
# STDOUT: (3, 2) ([], False)
# STDOUT: (3, 3) ([((0, 13), ('xxxxxxxxxxxx',))], True)
# STDOUT: (3, 4) ([], False)
# STDOUT: (3, 5) ([], False)
# STDOUT: (3, 6) ([((123, 136), ('xxxxxxxxxxxx',)), ((278, 291), ('xxxxxxxxxxxx',)), ((433, 446), ('xxxxxxxxxxxx',)), ((588, 601), ('xxxxxxxxxxxx',)), ((743, 756), ('xxxxxxxxxxxx',)), ((898, 911), ('xxxxxxxxxxxx',))], True)
# STDOUT: (4, 0) ([], False)
# STDOUT: (4, 1) ([((0, 2), ('e',)), ((7, 9), ('E',)), ((11, 13), ('e',))], True)
# STDOUT: (4, 2) ([], False)
# STDOUT: (4, 3) ([], False)
# STDOUT: (4, 4) ([], False)
# STDOUT: (4, 5) ([], False)
# STDOUT: (4, 6) ([((82, 84), ('e',)), ((89, 91), ('E',)), ((93, 95), ('e',)), ((237, 239), ('e',)), ((244, 246), ('E',)), ((248, 250), ('e',)), ((392, 394), ('e',)), ((399, 401), ('E',)), ((403, 405), ('e',)), ((547, 549), ('e',)), ((554, 556), ('E',)), ((558, 560), ('e',))], True)
# STDOUT: (5, 0) ([((23, 29), ('link',))], True)
# STDOUT: (5, 1) ([], False)
# STDOUT: (5, 2) ([((5, 9), ('a😀',))], False)
# STDOUT: (5, 3) ([], False)
# STDOUT: (5, 4) ([], False)
# STDOUT: (5, 5) ([], False)
# STDOUT: (5, 6) ([((23, 29), ('link',)), ((113, 117), ('a😀',)), ((178, 184), ('link',)), ((268, 272), ('a😀',)), ((333, 339), ('link',)), ((423, 427), ('a😀',)), ((488, 494), ('link',)), ((578, 582), ('a😀',)), ((643, 649), ('link',)), ((733, 737), ('a😀',)), ((798, 804), ('link',)), ((888, 892), ('a😀',))], True)
# STDOUT: (6, 0) ([], False)
# STDOUT: (6, 1) ([], False)
# STDOUT: (6, 2) ([((1, 4), ())], False)
# STDOUT: (6, 3) ([], False)
# STDOUT: (6, 4) ([], False)
# STDOUT: (6, 5) ([], False)
# STDOUT: (6, 6) ([((109, 112), ()), ((264, 267), ()), ((419, 422), ()), ((574, 577), ()), ((729, 732), ()), ((884, 887), ())], True)
