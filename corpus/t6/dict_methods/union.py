# tier: 6
# features: dict_methods, dict, union
# expect: stdout
a = {"a": 1, "b": 2}
b = {"b": 3, "c": 4}
print(a | b, a, b)
a |= [("d", 5), ("a", 9)]
print(a)
try:
    a | [("z", 1)]
except TypeError as e:
    print(type(e).__name__)
