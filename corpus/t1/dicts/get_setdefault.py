# tier: 1
# features: dicts, dict
# expect: stdout
d = {"a": None}
print(d.get("a", 4), d.get("b", 4), d)
print(d.setdefault("a", 5), d.setdefault("b", []))
d["b"].append(1)
print(d)
