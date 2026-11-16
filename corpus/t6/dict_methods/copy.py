# tier: 6
# features: dict_methods, dict, copy
# expect: stdout
a = {"x": []}
b = a.copy()
b["x"].append(1)
b["y"] = 2
print(a, b, a is b)
