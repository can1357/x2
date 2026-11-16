# tier: 1
# features: dicts, dict, set
# expect: stdout
d = {"a": 1, "b": 2}
print(sorted(d.keys() & {"b", "c"}))
print(sorted(d.items() | {("c", 3)}))
print(d.keys() == {"a", "b"}, d.values() == d.values())
