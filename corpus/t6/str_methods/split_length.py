# tier: 6
# features: str_methods, split, jit
# expect: stdout
class Changed(str):
    def upper(self):
        return self

    def split(self):
        return [self, "override"]


def inspect(fields):
    print(type(fields).__name__, fields)
    return 10


def plain(rows):
    total = 0
    for length, text in rows:
        total += length(text.split())
    return total


def upper(rows):
    total = 0
    for length, text in rows:
        total += length(text.upper().split())
    return total


rows = [(len, "  one\t two\x1c\nthree  ")] * 100
rows += [(len, s) for s in ("", " \t", "a\x85b\xa0c", "字\u2028\u3000ß", "a\ud800 b")]
rows += [(len, Changed("one")), (inspect, "ß\u2003ab"), (inspect, Changed("other"))]
print(plain(rows), upper(rows))


def kept(texts):
    for text in texts:
        n = len(parts := text.upper().split())
    return n, parts


print(kept(["a b"] * 100 + ["ß ﬁ"]))
