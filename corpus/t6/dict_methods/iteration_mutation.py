# tier: 6
# features: dict_methods, dict, iteration_mutation
# expect: stdout
d = {"a": 1, "b": 2}
it = iter(d)
print(next(it))
d["b"] = 3
print(next(it))
it = iter(d)
d["c"] = 4
try:
    next(it)
except RuntimeError as e:
    print(type(e).__name__)
