# RUN: %tiers %s
"""`re` scans over UCS-2 and UCS-4 subjects where most characters start no match, cold and
hot: markup classes, a folded URL alternation, word boundaries, the Kelvin sign under
IGNORECASE, astral patterns, negated classes, and long documents with sparse matches."""

import re

BASE = ["prose with **bold**, a [link](https://example.com) and \U0001F680 emoji,\nwww.x.org",
        "\u212aelvin kay \U0001F600 K", "\u8a9e\u8a9e plain \\[ math $$", "a\U0001F600b word wordy sword", "",
        "\U0001F600", "plain ascii words only"]
DOCS = BASE + ["\n\n".join(BASE), ("\n\n".join(BASE) + "x" * 300) * 4]
PATTERNS = [re.compile(r"[\\`<\[!*_~\n]"), re.compile(r"https?://|ftp://|www\.", re.I), re.compile(r"\bword\b"),
            re.compile(r"k", re.I), re.compile("\U0001F600"), re.compile(r"[^a]b"), re.compile(r"\$\$|\\\[")]

seen = {}
for _ in range(60):
    for d, doc in enumerate(DOCS):
        for p, pattern in enumerate(PATTERNS):
            seen[p, d] = ([m.span() for m in pattern.finditer(doc)][:40], pattern.search(doc, 5) is not None)
for key, value in sorted(seen.items()):
    print(key, value)

# STDOUT: (0, 0) ([(11, 12), (12, 13), (17, 18), (18, 19), (23, 24), (63, 64)], True)
# STDOUT: (0, 1) ([], False)
# STDOUT: (0, 2) ([(9, 10), (10, 11)], True)
# STDOUT: (0, 3) ([], False)
# STDOUT: (0, 4) ([], False)
# STDOUT: (0, 5) ([], False)
# STDOUT: (0, 6) ([], False)
# STDOUT: (0, 7) ([(11, 12), (12, 13), (17, 18), (18, 19), (23, 24), (63, 64), (73, 74), (74, 75), (89, 90), (90, 91), (100, 101), (101, 102), (110, 111), (111, 112), (132, 133), (133, 134), (134, 135), (135, 136), (137, 138), (138, 139)], True)
# STDOUT: (0, 8) ([(11, 12), (12, 13), (17, 18), (18, 19), (23, 24), (63, 64), (73, 74), (74, 75), (89, 90), (90, 91), (100, 101), (101, 102), (110, 111), (111, 112), (132, 133), (133, 134), (134, 135), (135, 136), (137, 138), (138, 139), (472, 473), (473, 474), (478, 479), (479, 480), (484, 485), (524, 525), (534, 535), (535, 536), (550, 551), (551, 552), (561, 562), (562, 563), (571, 572), (572, 573), (593, 594), (594, 595), (595, 596), (596, 597), (598, 599), (599, 600)], True)
# STDOUT: (1, 0) ([(30, 38), (64, 68)], True)
# STDOUT: (1, 1) ([], False)
# STDOUT: (1, 2) ([], False)
# STDOUT: (1, 3) ([], False)
# STDOUT: (1, 4) ([], False)
# STDOUT: (1, 5) ([], False)
# STDOUT: (1, 6) ([], False)
# STDOUT: (1, 7) ([(30, 38), (64, 68)], True)
# STDOUT: (1, 8) ([(30, 38), (64, 68), (491, 499), (525, 529), (952, 960), (986, 990), (1413, 1421), (1447, 1451)], True)
# STDOUT: (2, 0) ([], False)
# STDOUT: (2, 1) ([], False)
# STDOUT: (2, 2) ([], False)
# STDOUT: (2, 3) ([(4, 8)], False)
# STDOUT: (2, 4) ([], False)
# STDOUT: (2, 5) ([], False)
# STDOUT: (2, 6) ([], False)
# STDOUT: (2, 7) ([(116, 120)], True)
# STDOUT: (2, 8) ([(116, 120), (577, 581), (1038, 1042), (1499, 1503)], True)
# STDOUT: (3, 0) ([(27, 28)], True)
# STDOUT: (3, 1) ([(0, 1), (7, 8), (13, 14)], True)
# STDOUT: (3, 2) ([], False)
# STDOUT: (3, 3) ([], False)
# STDOUT: (3, 4) ([], False)
# STDOUT: (3, 5) ([], False)
# STDOUT: (3, 6) ([], False)
# STDOUT: (3, 7) ([(27, 28), (75, 76), (82, 83), (88, 89)], True)
# STDOUT: (3, 8) ([(27, 28), (75, 76), (82, 83), (88, 89), (488, 489), (536, 537), (543, 544), (549, 550), (949, 950), (997, 998), (1004, 1005), (1010, 1011), (1410, 1411), (1458, 1459), (1465, 1466), (1471, 1472)], True)
# STDOUT: (4, 0) ([], False)
# STDOUT: (4, 1) ([(11, 12)], True)
# STDOUT: (4, 2) ([], False)
# STDOUT: (4, 3) ([(1, 2)], False)
# STDOUT: (4, 4) ([], False)
# STDOUT: (4, 5) ([(0, 1)], False)
# STDOUT: (4, 6) ([], False)
# STDOUT: (4, 7) ([(86, 87), (113, 114), (136, 137)], True)
# STDOUT: (4, 8) ([(86, 87), (113, 114), (136, 137), (547, 548), (574, 575), (597, 598), (1008, 1009), (1035, 1036), (1058, 1059), (1469, 1470), (1496, 1497), (1519, 1520)], True)
# STDOUT: (5, 0) ([(12, 14)], True)
# STDOUT: (5, 1) ([], False)
# STDOUT: (5, 2) ([], False)
# STDOUT: (5, 3) ([(1, 3)], False)
# STDOUT: (5, 4) ([], False)
# STDOUT: (5, 5) ([], False)
# STDOUT: (5, 6) ([], False)
# STDOUT: (5, 7) ([(12, 14), (113, 115)], True)
# STDOUT: (5, 8) ([(12, 14), (113, 115), (473, 475), (574, 576), (934, 936), (1035, 1037), (1395, 1397), (1496, 1498)], True)
# STDOUT: (6, 0) ([], False)
# STDOUT: (6, 1) ([], False)
# STDOUT: (6, 2) ([(9, 11), (17, 19)], True)
# STDOUT: (6, 3) ([], False)
# STDOUT: (6, 4) ([], False)
# STDOUT: (6, 5) ([], False)
# STDOUT: (6, 6) ([], False)
# STDOUT: (6, 7) ([(100, 102), (108, 110)], True)
# STDOUT: (6, 8) ([(100, 102), (108, 110), (561, 563), (569, 571), (1022, 1024), (1030, 1032), (1483, 1485), (1491, 1493)], True)
