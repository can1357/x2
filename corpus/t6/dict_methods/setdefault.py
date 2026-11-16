# tier: 6
# features: dict_methods, dict, setdefault
# expect: stdout
d = {"a": None}
print(d.setdefault("a", 3), d.setdefault("b", []))
d["b"].append(1)
print(d)
