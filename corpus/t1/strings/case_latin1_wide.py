# tier: 1
# features: strings, str
# expect: stdout
"""Case mappings across ASCII, Latin-1 (with the escaping sharp s, micro and y-diaeresis),
wide and astral strings; isascii() and literal equality probe the result storage."""


class S(str):
    pass


samples = [
    "",
    "a",
    "A",
    "hello World",
    "\xe0\xc0\xdf\xb5\xff\xaa\xba",
    "stra\xdfe",
    "\xb5",
    "\xff",
    "\xe9",
    "caf\xe9 CAF\xc9 \xd7\xf7",
    "\u0391\u03a3",
    "\u039f\u0394\u039f\u03a3 \u03a3",
    "\u1e9e\u0130i\u0131",
    "\ufb01x",
    "\U00010428\U00010400",
    "a\ud800b",
    "they're bill's friends",
    "x1y2 z",
    " ".join(["alpha", "Beta", "gamma", "DELTA", "\xe9t\xe9", "x"] * 12),
]
for text in samples:
    for name in ("upper", "lower", "casefold", "title", "capitalize", "swapcase"):
        result = getattr(text, name)()
        print(name, ascii(result), len(result), result.isascii(), result == eval(ascii(result)))
    result = S(text).lower()
    print("subclass", type(result).__name__, ascii(result))
