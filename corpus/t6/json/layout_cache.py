# tier: 6
# features: json
# expect: stdout
import json

# Many small layouts, decoded repeatedly: more than the scanner's layout windows, so layouts
# evict each other and come back.
docs = []
for round_ in range(3):
    for width in range(1, 10):
        for variant in range(3):
            keys = [f"k{variant}_{i}" for i in range(width)]
            text = "{" + ",".join(f'"{k}": {i * round_}' for i, k in enumerate(keys)) + "}"
            docs.append(json.loads(text))
print(len(docs), docs[0], docs[-1])
print(sum(len(d) for d in docs), sorted(docs[30].items()))

# Equal keys of one document are one object, and repeated layouts across documents agree.
a = json.loads('[{"x": 1, "y": 2}, {"x": 3, "y": 4}]')
b = json.loads('{"x": 5, "y": 6}')
print(a, b, list(a[0])[0] is list(a[1])[0], list(a[0]) == list(b))

# A repeated key keeps its first position and its last value.
print(json.loads('{"a": 1, "b": 2, "a": 3}'), json.loads('{"a": 1, "a": 2}'))

# Decoded dicts are ordinary dicts.
d = json.loads('{"p": 1, "q": 2}')
d["r"] = 3
del d["p"]
d["p"] = 4
print(d, len(d), "q" in d, d.get("p"), d == {"q": 2, "r": 3, "p": 4})
e = json.loads('{"p": 1, "q": 2}')
print(e, e == {"p": 1, "q": 2})
e.clear()
print(e, json.loads('{"p": 7, "q": 8}'))

# Keys the key cache cannot hold: escapes, wide characters and long keys.
print(json.loads('{"a\\nb": 1, "c": 2}'), json.loads('{"\\u00e9": 1, "c": 2}'))
print(json.loads('{"\u03c0": 1, "c": 2}'), json.loads('{"' + "k" * 80 + '": 1}').keys())

# Hooks still see dicts they may change.
def hook(obj):
    obj["seen"] = len(obj)
    return obj

print(json.loads('[{"a": 1}, {"a": 2}, {"a": 3, "b": 4}]', object_hook=hook))
print(json.loads('{"a": 1, "b": 2}', object_pairs_hook=lambda pairs: pairs))
