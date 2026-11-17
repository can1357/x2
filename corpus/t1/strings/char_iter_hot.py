# tier: 1
# features: strings, str, loops, jit
# expect: stdout
# Character loops hot enough to trace over ASCII, Latin-1, wide, astral and surrogate strs
# (one loop site seeing every width), iterators consumed partly by next() and then
# exhausted, and empty strs.


def quote(value):
    parts = ['"']
    for char in value:
        if char == '"':
            parts.append('\\"')
        elif char == "\\":
            parts.append("\\\\")
        elif ord(char) < 32:
            parts.append("\\u%04x" % ord(char))
        else:
            parts.append(char)
    parts.append('"')
    return "".join(parts)


samples = ["", "plain ascii", 'say "hi"\\now', "tab\tend\n", "caf\xe9 \xff\xfe",
           "\u0122\u0122\"", "\U00010022\U0001005c\"", "\ud822\udc22\"", "\x00\x00a",
           "a" * 70 + '"' + "\xff" * 3]
total = []
for round_number in range(400):
    for text in samples:
        total.append(len(quote(text)))
print(sum(total), total[: len(samples)])
for text in samples:
    print(ascii(quote(text)))

steps = []
for round_number in range(300):
    it = iter("ab\xe9" if round_number % 2 else "xyz")
    first = next(it)
    rest = [c for c in it]
    steps.append((first, rest, next(it, "done")))
print(steps[:2], len(steps))

mixed = []
for round_number in range(300):
    text = ("ab\u20ac" if round_number % 3 == 0 else "abc") + str(round_number % 7)
    seen = 0
    for char in text:
        if char == "b":
            seen += 10
        elif char == "\u20ac":
            seen += 100
        else:
            seen += 1
    mixed.append(seen)
print(sum(mixed), mixed[:6])
