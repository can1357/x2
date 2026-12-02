# RUN: %tiers %s
"""Slices long enough to share their source's storage behave like copies: content, width,
hashing, equality, dict keys, concatenation, slices of slices, and the source's own value
after more appends. Runs in hot loops so the JIT tiers read the shared units too."""

SAMPLES = [
    "ascii text, ",
    "caf\u00e9 cr\u00e8me, ",
    "\u8a9e\u6587 mixed, ",
    "rocket \U0001f680 launch, ",
]


def digest(text):
    total = 0
    for i, ch in enumerate(text):
        total = (total * 31 + ord(ch) + i) % 1_000_000_007
    return total


def check(sample):
    base = (sample * 64)[:600]
    part = base[5:500]
    inner = part[7:400]
    copy = "".join(list(inner))
    table = {inner: 1}
    widths = max(map(ord, inner)) > 0xFFFF, max(map(ord, inner)) > 0xFF
    return [
        len(part), len(inner), part == base[5:500], inner == base[12:405], inner == copy,
        hash(inner) == hash(copy), table.get(copy), digest(inner), widths,
        (part + "!")[-3:], ("<" + inner)[:4], part[::-1][:3], inner.find(sample[2:6]),
        part.count(sample[:3]), inner.upper()[:6], part.split(",")[1][:5], part[-1], inner[0],
    ]


for sample in SAMPLES:
    print(check(sample))


def tokens(text):
    # A lexer that advances through `rest = rest[n:]`: every rest is a slice of a slice.
    rest = text
    count = 0
    total = 0
    while rest:
        cut = rest.find(" ") + 1 or len(rest)
        total += ord(rest[0]) + len(rest[:cut])
        rest = rest[cut:]
        count += 1
    return count, total


for sample in SAMPLES:
    print(tokens(sample * 200))

grown = "abcdefgh" * 8
saved = []
for i in range(64):
    grown += "abcdefgh"
    if i % 16 == 0:
        saved.append(grown[3:len(grown) - 2])
print([len(s) for s in saved], [s[:5] + s[-3:] for s in saved], grown[-10:])
# STDOUT: [495, 393, True, True, True, True, 1, 871611096, (False, False), 'te!', '<asc', 'et ', 2, 41, 'ASCII ', ' asci', 'e', 'a']
# STDOUT: [495, 393, True, True, True, True, 1, 663201547, (False, False), 'rè!', '<caf', 'èrc', 2, 41, 'CAFÉ C', ' café', 'è', 'c']
# STDOUT: [495, 393, True, True, True, True, 1, 904486796, (False, True), ', !', '< mi', ' ,d', 0, 49, ' MIXED', ' 語文 m', ' ', ' ']
# STDOUT: [495, 393, True, True, True, True, 1, 956648127, (True, True), 't !', '<nch', ' te', 7, 29, 'NCH, R', ' rock', ' ', 'n']
# STDOUT: (400, 45000)
# STDOUT: (400, 42000)
# STDOUT: (400, 7121000)
# STDOUT: (600, 25775800)
# STDOUT: [67, 195, 323, 451] ['defghdef', 'defghdef', 'defghdef', 'defghdef'] ghabcdefgh
