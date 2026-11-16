# tier: 7
# features: kernel, recursion, str, dict
# expect: stdout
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
    raise TypeError("unsupported JSON value")


def main():
    document = {
        "title": 'small "document"\\\n',
        "active": True,
        "missing": None,
        "rows": [
            {"name": "row" + str(i), "count": i, "ratio": i / 8,
             "values": [i, False, None, "tab\tend", [i + 1, i + 2]]}
            for i in range(3)
        ],
    }
    checksum = 0
    for i in range(3):
        document["rows"][0]["count"] = i % 100
        result = encode(document)
        checksum += len(result) + ord(result[17]) + ord(result[-2])
    print(checksum, len(result))
    print(result[:36], result[-24:])


main()
