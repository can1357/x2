# tier: 6
# features: dict_methods, dict, popitem
# expect: stdout
d = {"a": 1, "b": 2}
d["a"] = 3
print(d.popitem(), d.popitem())
try:
    d.popitem()
except KeyError as e:
    print(type(e).__name__)
