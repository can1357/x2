# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT-FILE: jit_str_calls.py.out

# Fused string calls (`sep.join(s.split(old))`, `len(s.encode())`) against CPython: each case
# runs in a hot loop, and the inputs change mid-loop so the fused groups exit to the interpreter.


class S(str):
    pass


def split_join(cases, rounds):
    out = []
    for text, old, sep in cases:
        last = None
        total = 0
        for i in range(rounds):
            last = sep.join(text.split(old))
            total += len(last)
        out.append((last, total))
    return out


def split_join_mixed(items, rounds):
    total = 0
    seen = []
    for i in range(rounds):
        text, old, sep = items[(i // 50) % len(items)]
        try:
            r = sep.join(text.split(old))
        except ValueError as e:
            r = "E:" + str(e)
        total += len(r)
        if i % 50 == 0:
            seen.append(r)
    return total, seen


SPLIT_CASES = [
    ("abc", "x", "-"),
    ("a,b,,c", ",", ";"),
    ("aaaa", "aa", "b"),
    ("aaa", "aa", "<>"),
    (",a,b,", ",", "+"),
    ("one two", " ", "$&"),
    ("caf\xe9 au lait", "\xe9", "e"),
    ("\u0100\u0101\u0100", "\u0101", "\u4e2d"),
    ("a\U0001f600b\U0001f600c", "\U0001f600", "--"),
    ("x\ud800y", "\ud800", "|"),
    ("", "a", "b"),
    ("abc", "abc", ""),
]

for row in split_join(SPLIT_CASES, 300):
    print(ascii(row))

print(ascii(split_join_mixed([
    ("a.b.c", ".", "/"),
    ("p q", " ", "_"),
    ("abc", "", "-"),
    ("x\U0001f600y", "\U0001f600", "!"),
    ("m-n", "-", "$&$1"),
], 1000)))

subclassed = split_join([(S("a b c"), " ", S("+"))], 300)
print(ascii(subclassed), type(subclassed[0][0]).__name__)


def encoded(texts, rounds):
    out = []
    for text in texts:
        total = 0
        for i in range(rounds):
            total += len(text.encode())
        out.append(total)
    return out


def encoded_utf8(texts, rounds):
    out = []
    for text in texts:
        total = 0
        for i in range(rounds):
            total += len(text.encode("utf-8"))
        out.append(total)
    return out


TEXTS = ["", "a", "hello world", "caf\xe9", "\xff" * 7, "\u4e2d\u6587", "\u0100x",
         "\U0001f600", "a\U0001f600\u4e2d\xe9z", S("sub\xe9")]
print(encoded(TEXTS, 200))
print(encoded_utf8(TEXTS, 200))


def encode_mixed(rounds):
    texts = ["ascii", "\xe9\xe8", "\u20ac", "\U00010348", "lone\udc80", "ok"]
    total = 0
    errors = []
    for i in range(rounds):
        text = texts[(i // 40) % len(texts)]
        try:
            total += len(text.encode())
        except UnicodeEncodeError as e:
            if len(errors) < 2:
                errors.append((type(e).__name__, str(e)))
    return total, errors


print(encode_mixed(1200))


def other_codecs(rounds):
    text = "caf\xe9 \u20ac"
    totals = [0, 0, 0, 0, 0, 0]
    for i in range(rounds):
        totals[0] += len(text.encode("utf-16"))
        totals[1] += len(text.encode("utf-8", "strict"))
        totals[2] += len(text.encode("ascii", "replace"))
        totals[3] += len(text.encode(encoding="utf-8"))
        totals[4] += len(text.encode("UTF-8"))
        totals[5] += len("x\ud800".encode("utf-8", "surrogatepass"))
    return totals


print(other_codecs(300))

try:
    for i in range(300):
        len(("ok" if i < 250 else "\ud800").encode())
except UnicodeEncodeError as e:
    print(i, type(e).__name__, e)

try:
    for i in range(300):
        "-".join("abc".split("" if i == 260 else "b"))
except ValueError as e:
    print(i, type(e).__name__, e)
