# tier: 1
# features: dicts, dict
# expect: stdout
d = {"a": 1, "b": 2}
print(d.pop("a"), d.pop("missing", 9), d)
d["c"] = 3
print(d.popitem(), d.popitem(), d)
