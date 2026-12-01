# tier: 6
# features: json
# expect: stdout
import json

# Documents with whitespace gaps of every kind and length around tokens, decoded many times
# in a loop (so the call compiles), with their errors and positions; then the same decoder
# under hooks and constants, and raw_decode of one term of a long string.
gaps = ["", " ", "\n", "\t\r\n ", " " * 63, "\n" + " " * 64, " \t" * 70, "\r" * 200]

def document(i):
    gap = gaps[i % len(gaps)]
    other = gaps[(i * 3 + 1) % len(gaps)]
    items = [f"{gap}{x}{other}" for x in ("1.5", "-0", "true", "false", "null", '"s"', "[]")]
    body = gap + "[" + ",".join(items) + "," + other + '{"k"' + gap + ":" + other + "[1,2]}]"
    return body + other

totals = []
for i in range(400):
    value = json.loads(document(i))
    totals.append(len(json.dumps(value)))
print(sum(totals), json.loads(document(5)), json.loads(document(7)))
for text in ["[1,]", "[1 2]", '{"a" 1}', "[" + " " * 150 + "1," + " " * 150 + "]x",
             " " * 300 + "nul", "[true" + " " * 70, "", "  ", '["a\x01"]', "[1e]", "[-]",
             "[NaN, Infinity, -Infinity" + " " * 130 + "]", "[-Inf]", "{" + " " * 200]:
    found = []
    for _ in range(60):
        try:
            found.append(json.loads(text))
        except json.JSONDecodeError as error:
            found.append((error.msg, error.pos, error.lineno, error.colno))
    print(repr(text[:12]), len(set(map(repr, found))), found[-1])

for decoder in [json.JSONDecoder(parse_constant=lambda name: name.lower()),
                json.JSONDecoder(object_hook=lambda d: sorted(d)),
                json.JSONDecoder(parse_float=lambda s: s + "!"),
                json.JSONDecoder(array_hook=tuple)]:
    seen = [decoder.decode('[NaN, {"b": 1, "a": 2.5}, [3, 4.0]]' + " " * 140) for _ in range(60)]
    print(seen[-1])

long = '[1, 2] ' + " " * 5000 + '{"x": [true]}' + " " * 5000
decoder = json.JSONDecoder()
index = 0
parts = []
while index < len(long):
    value, index = decoder.raw_decode(long, index)
    parts.append(value)
    while index < len(long) and long[index] == " ":
        index += 1
print(parts, index)
print(json.loads(" " * 5000 + "[" + " , ".join(["1.25"] * 400) + "]" + "\n" * 999)[-3:])
