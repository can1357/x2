# tier: 1
# features: dicts, jit
# expect: stdout
# Dict-items loops whose recorded step found the iterator exhausted, entered later with an
# item left: a dict that grows between short loops, and a generator expression over the
# items of each dict of a list (its continuation trace recorded at the last item).


def grow(n):
    d = {}
    counts = []
    for i in range(n):
        for k, v in d.items():
            pass
        d[i % 5] = i
        c = 0
        for k, v in d.items():
            c += k + 1
        counts.append(c)
    return counts


def quote(value):
    parts = ['"']
    for char in value:
        parts.append(char)
    return "".join(parts)


def encode(value):
    if value is None:
        return "null"
    if isinstance(value, str):
        return quote(value)
    if isinstance(value, (int, float)):
        return str(value)
    if isinstance(value, list):
        return "[" + ",".join(encode(item) for item in value) + "]"
    return "{" + ",".join(quote(key) + ":" + encode(item) for key, item in value.items()) + "}"


def documents(n):
    rows = {"rows": [{"k" + str(i): i, "s": "v" + str(i), "f": i / 4, "n": None, "t": i % 2 == 0}
                     for i in range(6)]}
    checksum = 0
    for r in range(n):
        text = encode(rows)
        checksum += len(text) + ord(text[r % len(text)])
    return checksum, text[:40]


print(grow(12))
print(documents(300))
