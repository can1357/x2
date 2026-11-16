# tier: 6
# features: list_methods, list, sort
# expect: stdout
x = [(1, "a"), (0, "b"), (1, "c")]
print(x.sort(key=lambda p: p[0], reverse=True), x)
