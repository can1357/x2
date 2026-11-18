# tier: 6
# features: str, join
# expect: stdout
# Strings rebuilt by concatenation keep their append buffers alive across collections: each
# `"[" + ",".join(...) + "]"` result is kept in a list while large byte strings and lists
# keep the collector busy, then every kept string is joined and checked. A collector that
# frees a live string's buffer (Nov 18: large buffers kept young past the minor that
# promoted their owner) reads freed memory here.
kept = []
pressure = []
for round_ in range(5):
    n = 1500 + round_ * 50
    text = "[" + ",".join(str(i) for i in range(n)) + "]"
    text = text + "," + text[1:-1]
    kept.append(text)
    pressure.append(b"x" * (40000 + round_ * 997))
    pressure.append(list(range(round_ * 50)))
    if len(pressure) > 6:
        del pressure[:3]

total = 0
for index, text in enumerate(kept):
    n = 1500 + index * 50
    expected = ",".join(str(i) for i in range(n))
    assert text == "[" + expected + "]," + expected, index
    total += len(text)
print(len(kept), total)
print(",".join(kept)[-40:])
