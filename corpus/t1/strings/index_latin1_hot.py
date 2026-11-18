# tier: 1
# features: strings, subscripts, loops, jit
# expect: stdout


class Text(str):
    def __getitem__(self, index):
        return "Z"


class PlainText(str):
    pass


def probe(cases, cached):
    total, matches = 0, 0
    tail = []
    for text, index in cases:
        try:
            char = text[index]
            point = ord(char)
            total += {char: point}[cached] if char == cached else point
            matches += char is cached
            tail.append(point)
        except IndexError:
            tail.append("IndexError")
    print(total, matches, tail[-9:])


cached = chr(233)
for good, short, out in [(1, "é", 2), (-2, "é", -3)]:
    # Start with one stable layout and index sign so later cases hit guard exits.
    probe([("éé", good)] * 300 + [
        (short, good), ("éé", out), ("éΩ", -1), ("é🙂", -1), ("éΩ", 0),
        (Text("éé"), good), (PlainText("éé"), good), ("aé", True), ("éé", 1 << 80),
    ], cached)
