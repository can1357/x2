# tier: 6
# features: dict_methods, dict, pop
# expect: stdout
d = {"a": 1}
print(d.pop("a"), d.pop("x", 9), d)
try:
    d.pop("x")
except KeyError as e:
    print(type(e).__name__)
