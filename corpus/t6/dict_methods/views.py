# tier: 6
# features: dict_methods, dict, views
# expect: stdout
d = {"a": 1}
k, v, i = d.keys(), d.values(), d.items()
d["b"] = 2
print(list(k), list(v), list(i))
print(list(reversed(d)), list(reversed(k)), list(reversed(v)), list(reversed(i)))
print(sorted(k & {"b", "c"}))
