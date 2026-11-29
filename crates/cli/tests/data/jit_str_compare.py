# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT-FILE: jit_str_compare.py.out

# String compares the tracing JIT records without temporaries: ordering of two strs (one
# character against a constant or a char-table str, else the code-point order),
# `x.lower() == y.lower()` and its one-sided forms, `s[a:b] == t` and `len(s[a:b])`.
# Every section runs its cases REPS times in one hot loop: the first round is printed, later
# rounds (recorded and compiled) count disagreements with it.

REPS = 60


class Text(str):
    def lower(self):
        return "sub:" + str.lower(self)


class Fake:
    def __init__(self, text):
        self.text = text

    def lower(self):
        return self.text


ORDER = ["", "a", "b", "ab", "abc", "abd", "B", "z", "\xe9", "\xe9t\xe9", "\xff", "\u0100",
         "\u20ac", "\ue000", "\uffff", "\U0001f600", "\U0001f600a", "a\U0001f600", "aa"]


def ordering():
    first = []
    bad = 0
    for r in range(REPS):
        row = []
        for a in ORDER:
            for b in ORDER:
                bits = (a < b) * 1 + (a <= b) * 2 + (a > b) * 4 + (a >= b) * 8
                if a < b:
                    bits += 16
                if a >= b:
                    bits += 32
                row.append(bits)
        if r == 0:
            first = row
        elif row != first:
            bad += 1
    return first, bad


def one_char():
    text = "Hello, W\xf6rld! zz \xe9\xff~ \u20ac\U0001f600 ab"
    first = []
    bad = 0
    for r in range(REPS):
        row = []
        for c in text:
            bits = 0
            if c < "m":
                bits += 1
            if c <= "\xe9":
                bits += 2
            if "a" > c:
                bits += 4
            if c >= " ":
                bits += 8
            bits += (c < "z") * 16 + ("\xff" >= c) * 32
            for d in "aZ\xe9":
                bits += (c < d) * 64
            row.append(bits)
        for i in range(len(text)):
            row.append((text[i] < "n") + (text[i] > text[-1]) * 2)
        if r == 0:
            first = row
        elif row != first:
            bad += 1
    return first, bad


FOLD = [
    ("Hello", "hELLO"), ("Hello", "hELLo!"), ("", ""), ("a", ""), ("ABC", "abc"),
    ("\xc9t\xc9", "\xe9t\xe9"), ("stra\xdfe", "STRASSE"), ("STRASSE", "stra\xdfe"),
    ("\xdf", "ss"), ("\xdf", "SS"), ("\xff", "\u0178"), ("\xff", "\xff"), ("\xb5", "\u039c"),
    ("\xb5", "\u03bc"), ("\xb5", "\xb5"), ("\u039f\u0394\u039f\u03a3", "\u03bf\u03b4\u03bf\u03c2"),
    ("\u039f\u0394\u039f\u03a3", "\u03bf\u03b4\u03bf\u03c3"), ("\u03a3", "\u03c3"),
    ("A\u03a3", "a\u03c2"), ("\u0130", "i\u0307"), ("\u0130", "i"), ("\u0130", "\u0130"),
    ("\U0001f600", "\U0001f600"), ("Ab\U0001f600", "aB\U0001f600"), ("abc", "abcd"),
    ("\xc0\xd6\xd8\xde", "\xe0\xf6\xf8\xfe"), ("\xd7", "\xf7"), ("x", "X"),
]


def folding():
    first = []
    bad = 0
    for r in range(REPS):
        row = []
        for x, y in FOLD:
            bits = 0
            if x.lower() == y.lower():
                bits += 1
            if x.upper() != y.upper():
                bits += 2
            if x.casefold() == y.casefold():
                bits += 4
            bits += (x.lower() == y) * 8 + (y == x.lower()) * 16 + (x.upper() == y) * 32
            bits += (x.lower() == "hello") * 64 + ("STRASSE" != x.upper()) * 128
            bits += (x.lower() != y.lower()) * 256 + (y.upper() == x.upper()) * 512
            if "\u03bf\u03b4\u03bf\u03c2" == x.lower():
                bits += 1024
            kept = x.lower()
            if kept == y.lower():
                bits += 2048
            bits += len(kept) * 4096
            row.append(bits)
        if r == 0:
            first = row
        elif row != first:
            bad += 1
    return first, bad


def receivers():
    others = ["abc", "ABC", Text("ABC"), "abd", Fake("abc"), "AbC", Fake("x"), "abc"]
    first = []
    bad = 0
    for r in range(REPS):
        row = []
        for i in range(len(others) * 3):
            x = "aBc" if i % 2 else Text("aBc")
            y = others[i % len(others)]
            row.append((x.lower() == y.lower()) * 1 + (y.lower() != x.lower()) * 2
                       + (x.lower() == y) * 4)
        for y in others:
            x = "ABC"
            if x.lower() == y.lower():
                row.append(1)
            else:
                row.append(0)
        if r == 0:
            first = row
        elif row != first:
            bad += 1
    return first, bad


BOUNDS = [None, -12, -11, -5, -1, 0, 1, 2, 5, 10, 11, 12]
SLICED = ["hello world", "", "x", "\xe9t\xe9 caf\xe9", "\u20acuro \u20ac", "a\U0001f600b\U0001f600c"]
TARGETS = ["", "h", "hello", "world", "hello world", "hello world!", "lo w", "\xe9t", "\u20ac",
           "\U0001f600b", "uro \u20ac", "x"]


def slicing():
    first = []
    bad = 0
    for r in range(REPS):
        row = []
        for s in SLICED:
            for a in BOUNDS:
                for b in BOUNDS:
                    n = len(s[a:b])
                    hit = 0
                    for t in TARGETS:
                        if s[a:b] == t:
                            hit += 1
                        hit += (t != s[a:b]) * 2
                    row.append(n * 100 + hit)
            row.append(len(s[1:3]) + (s[1:3] == "el") * 10 + (s[:5] == "hello") * 100
                       + (s[-5:] == "world") * 1000 + len(s[:-1]) * 10000)
        if r == 0:
            first = row
        elif row != first:
            bad += 1
    return first, bad


def bytes_slices():
    data = [b"hello world", bytearray(b"hello"), b""]
    first = []
    bad = 0
    for r in range(REPS):
        row = []
        for s in data:
            for a in BOUNDS:
                row.append((s[a:5] == b"hello") + len(s[a:]) * 2 + (s[a:] == "hello") * 4)
        if r == 0:
            first = row
        elif row != first:
            bad += 1
    return first, bad


for name, section in [("ordering", ordering), ("one_char", one_char), ("folding", folding),
                      ("receivers", receivers), ("slicing", slicing), ("bytes", bytes_slices)]:
    values, bad = section()
    print(name, bad, values)
