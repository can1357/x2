# tier: 6
# features: dict_methods, dict, get
# expect: stdout
d = {"a": None}
print(d.get("a", 3), d.get("b"), d.get("b", 4), d)
