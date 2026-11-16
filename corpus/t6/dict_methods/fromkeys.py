# tier: 6
# features: dict_methods, dict, fromkeys
# expect: stdout
x = []
d = dict.fromkeys(["b", "a", "b"], x)
x.append(1)
print(d, d["a"] is d["b"])
print(dict.fromkeys("aa"))
