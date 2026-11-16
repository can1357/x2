# tier: 1
# features: dicts, dict
# expect: stdout
a = {"x": []}
b = a.copy()
b["x"].append(1)
b["y"] = 2
print(a, b, a == b)
print({"a": 1, "b": 2} == {"b": 2, "a": 1})
