# tier: 7
# features: py315, frozendict, sentinel, comprehensions, unpacking, json, match
# expect: stdout
# A layered configuration system built on frozendict snapshots, dict-unpacking
# comprehensions (PEP 798) and sentinel defaults.
import json

UNSET = sentinel("UNSET")
REQUIRED = sentinel("REQUIRED")

SCHEMA = frozendict({
    "host": ("str", "localhost"),
    "port": ("int", 8080),
    "debug": ("bool", False),
    "workers": ("int", REQUIRED),
    "tags": ("list", ()),
    "limits": ("dict", frozendict()),
})

DEFAULTS = frozendict({k: default for k, (_, default) in SCHEMA.items() if default is not REQUIRED})

LAYERS_JSON = [
    '{"host": "example.org", "tags": ["a", "b"]}',
    '{"port": 9000, "limits": {"cpu": 2, "mem": [1, 2]}}',
    '{"workers": 4, "debug": true, "tags": ["c"]}',
    '{"port": "not a number", "unknown": 1}',
]


def load_layer(text):
    return json.loads(text, object_pairs_hook=frozendict, array_hook=tuple)


def coerce(key, value):
    kind = SCHEMA[key][0]
    match kind, value:
        case "int", bool():
            raise TypeError(f"{key}: bool is not an int")
        case "int", int():
            return value
        case "int", str() if value.isdigit():
            return int(value)
        case "str", str():
            return value
        case "bool", bool():
            return value
        case "list", tuple():
            return value
        case "dict", frozendict():
            return value
        case _:
            raise TypeError(f"{key}: expected {kind}, got {type(value).__name__}")


def validate(layer):
    good, problems = {}, []
    for key, value in layer.items():
        if key not in SCHEMA:
            problems.append(f"unknown key {key!r}")
            continue
        try:
            good[key] = coerce(key, value)
        except TypeError as exc:
            problems.append(str(exc))
    return frozendict(good), problems


layers = [load_layer(text) for text in LAYERS_JSON]
for index, layer in enumerate(layers):
    print(index, layer)

validated = []
for index, layer in enumerate(layers):
    clean, problems = validate(layer)
    validated.append(clean)
    for problem in problems:
        print(f"layer {index}: {problem}")

merged = frozendict({**layer for layer in [DEFAULTS, *validated]})
print("merged:", merged)

# Concatenate list-valued settings across layers with a starred comprehension.
all_tags = (*layer.get("tags", ()) for layer in validated)
print("all tags:", list(all_tags))

missing = [k for k, (_, d) in SCHEMA.items() if d is REQUIRED and k not in merged]
print("missing required:", missing)


def lookup(config, dotted, default=UNSET):
    node = config
    for part in dotted.split("."):
        match node:
            case frozendict() if part in node:
                node = node[part]
            case tuple() if part.isdigit() and int(part) < len(node):
                node = node[int(part)]
            case _:
                if default is UNSET:
                    raise KeyError(dotted)
                return default
    return node


for path in ("host", "limits.cpu", "limits.mem.1", "limits.gpu", "tags.5"):
    try:
        print(path, "=", lookup(merged, path))
    except KeyError as exc:
        print(path, "missing", exc)
print("with default:", lookup(merged, "limits.gpu", 0))

# Snapshots are hashable, so identical configurations dedupe.
history = {merged: "v1"}
again = frozendict({**layer for layer in [DEFAULTS, *validated]})
history[again] = "v2"
print(len(history), history[merged])
print(json.dumps(merged, sort_keys=True))
diff = {k: (DEFAULTS.get(k, UNSET), v) for k, v in merged.items() if DEFAULTS.get(k, UNSET) != v}
for key, (old, new) in diff.items():
    print(f"changed {key}: {old!r} -> {new!r}")
