# tier: 1
# features: dicts, dict
# expect: stdout
d = {"a": 1}
k, v, i = d.keys(), d.values(), d.items()
d["b"] = 2
d["a"] = 3
print(list(k), list(v), list(i))
print("b" in k, 3 in v, ("a", 3) in i)
