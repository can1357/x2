# tier: 7
# features: py315, unicode, unicodedata, collections, comprehensions, unpacking
# expect: stdout
# Text statistics over multilingual input including Unicode 17.0 characters:
# grapheme clusters, blocks, case mapping and digit parsing.
import unicodedata as ud
from collections import Counter

documents = [
    "Caf\u00e9 \u00e0 la cr\u00e8me",
    "e\u0301t\u00e9 \U0001F468\u200d\U0001F469\u200d\U0001F467 \U0001F1EB\U0001F1F7",
    "\ua7ce\ua7cf \ua7d2\ua7d3 \ua7d4\ua7d5 new pairs",
    "Tolong Siki digits: \U00011de1\U00011de9\U00011de4\U00011de0",
    "CJK J: \U000323b0\U000323b1 symbols: \U0001cec0\U0001cec1",
    "\u0915\u094d\u0937\u093e \u0928\u092e\u0938\u094d\u0924\u0947",
]

for index, doc in enumerate(documents):
    clusters = [str(g) for g in ud.iter_graphemes(doc)]
    words = doc.split()
    print(index, "chars", len(doc), "graphemes", len(clusters), "words", len(words))

all_chars = [*doc for doc in documents]
print("total chars:", len(all_chars))
blocks = Counter(ud.block(c) for c in all_chars if not c.isspace())
for block, n in sorted(blocks.items(), key=lambda kv: (-kv[1], kv[0]))[:8]:
    print(f"  {n:3} {block}")

categories = Counter(ud.category(c) for c in all_chars)
print("categories:", sorted(categories.items()))

cased = sorted({*(c for c in doc if c.isupper() or c.islower()) for doc in documents})
new_cased = [c for c in cased if 0xA7CE <= ord(c) <= 0xA7D5]
print("new cased:", [f"U+{ord(c):04X}" for c in new_cased])
print("upper:", ascii(documents[2].upper()))
print("lower:", ascii(documents[2].lower()))
print("swapcase round trip:", documents[2].swapcase().swapcase() == documents[2])

digits = "".join(c for c in documents[3] if c.isdecimal())
print("digits:", ascii(digits), "value:", int(digits), "sum:", sum(ud.decimal(c) for c in digits))

emoji = [g for doc in documents for g in map(str, ud.iter_graphemes(doc)) if ud.extended_pictographic(g[0])]
print("pictographic clusters:", [ascii(e) for e in emoji])
breaks = Counter(ud.grapheme_cluster_break(c) for c in all_chars)
print("break classes:", sorted(breaks.items()))

ident = [w for doc in documents for w in doc.split() if w.isidentifier()]
print("identifier words:", len(ident), [ascii(w) for w in ident[:6]])
print("xid start of new letters:", all(ud.isxidstart(c) for c in "\ua7ce\U000323b0"))

left = Counter(documents[0].lower().replace(" ", ""))
right = Counter(documents[2].lower().replace(" ", ""))
print("letter symmetric difference:", sum((left ^ right).values()), len(left ^ right))

names = [ud.name(c, "?") for c in "\ua7ce\U00011de9\U000323b0\U0001cec0"]
print(names)
normalized = [ud.normalize("NFC", d) == d for d in documents]
print("already NFC:", normalized)
print("NFC of decomposed:", ascii(ud.normalize("NFC", "e\u0301t\u00e9")))
print("east asian widths:", [ud.east_asian_width(c) for c in "a\u00e9\U000323b0\U0001cec0\uff21"])


# Grapheme-aware truncation never splits a cluster.
def truncate(text, limit):
    out = []
    for cluster in ud.iter_graphemes(text):
        if len(out) == limit:
            return "".join(out) + "\u2026"
        out.append(str(cluster))
    return "".join(out)


for doc in documents[:2]:
    for limit in (3, 6):
        cut = truncate(doc, limit)
        print(limit, ascii(cut), len(cut))

# A table of the Unicode 17.0 additions used above.
for ch in sorted({c for doc in documents for c in doc if ud.block(c) in
                  ("Latin Extended-D", "Tolong Siki", "CJK Unified Ideographs Extension J",
                   "Miscellaneous Symbols Supplement")}):
    print(f"  U+{ord(ch):05X} {ud.category(ch)} {ud.bidirectional(ch):3} {ud.name(ch)}")

frequencies = Counter(w.casefold() for doc in documents for w in doc.split() if w.isalpha())
print("top words:", sorted(frequencies.items(), key=lambda kv: (-kv[1], kv[0]))[:5])
