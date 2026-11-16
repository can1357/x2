# tier: 6
# features: dict_methods, dict, update
# expect: stdout
d = {"a": 1}
print(d.update([("b", 2), ("a", 3)], c=4), d)
try:
    d.update([("x", 5), ("bad",)])
except ValueError as e:
    print(type(e).__name__, d)
