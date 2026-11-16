# tier: 6
# features: list_methods, list, append
# expect: stdout
x = []
x.append(x)
print(len(x), x[0] is x)
