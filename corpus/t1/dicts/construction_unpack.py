# tier: 1
# features: dicts, dict
# expect: stdout
d = {"a": 1, **{"b": 2, "a": 3}, "c": 4}
print(d, list(d))
print(dict([("x", 1), ("y", 2), ("x", 3)]))
