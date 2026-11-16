# tier: 1
# features: dicts, dict
# expect: stdout
a = {"a": 1, "b": 2}
b = {"b": 3, "c": 4}
print(a | b, b | a, a, b)
