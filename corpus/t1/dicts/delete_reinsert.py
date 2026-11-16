# tier: 1
# features: dicts, dict
# expect: stdout
d = {"a": 1, "b": 2, "c": 3}
d["b"] = 20
print(list(d.items()))
del d["b"]
d["b"] = 200
print(list(d.items()), list(reversed(d)))
