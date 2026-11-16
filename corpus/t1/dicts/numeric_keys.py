# tier: 1
# features: dicts, dict, int, float
# expect: stdout
d = {1: "int"}
d[1.0] = "float"
d[True] = "bool"
print(d, len(d), type(next(iter(d))).__name__)
print(d[1], d[1.0], d[True])
