# tier: 6
# features: dict_methods, dict, clear
# expect: stdout
d = {"a": 1}
v = d.keys()
print(d.clear(), list(v), d)
