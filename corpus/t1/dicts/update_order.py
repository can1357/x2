# tier: 1
# features: dicts, dict
# expect: stdout
d = {"a": 1, "b": 2}
d.update({"b": 20, "c": 3}, a=10, d=4)
print(list(d.items()))
d |= {"b": 200, "e": 5}
print(list(d.items()))
