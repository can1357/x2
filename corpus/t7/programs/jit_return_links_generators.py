# tier: 7
# features: program, jit, generators, calls
# expect: stdout
# Return links into generator frames (docs/contracts/jit.md §14.1): functions with entry
# traces return into the continuation traces of the generator expressions that called them,
# fed by a native consumer (`"".join`, `list`, `sum`) or resumed by `next()`; the continuation
# after the call in a fed generator runs on to its loop. Mixed callers and value kinds make the
# caller guards of the return links fail and grow further links.


def quote(value):
    parts = ['"']
    for char in value:
        if char == '"':
            parts.append('\\"')
        else:
            parts.append(char)
    parts.append('"')
    return "".join(parts)


def encode(value):
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, str):
        return quote(value)
    if isinstance(value, (int, float)):
        return str(value)
    if isinstance(value, list):
        return "[" + ",".join(encode(item) for item in value) + "]"
    if isinstance(value, dict):
        return "{" + ",".join(quote(key) + ":" + encode(item) for key, item in value.items()) + "}"
    raise TypeError("unsupported")


def twice(x):
    return x * 2


def pairs(items):
    for item in items:
        yield twice(item) + 1


def delegate(items):
    total = yield from pairs(items)
    return total


document = {
    "name": 'a "b"',
    "rows": [{"k" + str(i): i, "s": "v" + str(i), "f": i / 4, "n": None, "t": i % 2 == 0}
             for i in range(6)],
}
checksum = 0
for round in range(300):
    document["rows"][0]["k0"] = round % 7
    text = encode(document)
    checksum += len(text) + ord(text[round % len(text)])
    # The same functions returning into a generator resumed by `next()`, not fed.
    gen = (twice(i) + quote(str(i)).count('"') for i in range(5))
    checksum += next(gen) + next(gen)
    checksum += sum(twice(i) for i in range(8))
    checksum += sum(list(delegate(range(4))))
    if round == 150:
        # The callee changes: links into its old continuation must not run stale code.
        def twice(x):
            return x * 3
print(checksum)
print(text)
