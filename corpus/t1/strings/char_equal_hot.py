# tier: 1
# features: strings, str, loops, jit
# expect: stdout
# `==`/`!=` against one-character constants on either side in hot loops: code points whose
# low byte equals the constant's ('Ģ' is U+0122, '"' is U+0022; U+10022), longer and empty
# strs, characters made by indexing, chr() and join, and str subclasses with their own __eq__.


def classify(value):
    counts = [0, 0, 0, 0, 0]
    for char in value:
        if '"' == char:
            counts[0] += 1
        elif char == "\xff":
            counts[1] += 1
        elif char != "a":
            counts[2] += 1
        else:
            counts[3] += 1
        if char == "\x00":
            counts[4] += 1
    return counts


def compare_any(left, right):
    same = 0
    for _ in range(300):
        if left == right:
            same += 1
        if right != left:
            same += 1000
    return same


class Loose(str):
    def __eq__(self, other):
        return True

    __hash__ = str.__hash__


for text in ["", '"a"', "\u0122\xff\x00a", "\U00010022\"", "\ud822\"", "a" * 40 + "\xff"]:
    print(ascii(text), [classify(text) for _ in range(200)][-1])
print(compare_any(Loose("x"), '"'), compare_any('"', Loose("x")))
print([compare_any(s, '"') for s in ["\u0122", "\U00010022", "", "\x22", '""', chr(34)]])
built = ["".join(["a", "\xff"])[1], chr(0xFF), "xy\xff"[2], "\xff\u0100"[0], "\u01ff"]
print([compare_any(c, "\xff") for c in built], [compare_any("\xff", c) for c in built])
