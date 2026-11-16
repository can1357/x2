# tier: 4
# features: generators, genexpr
# expect: stdout
data = [1, 2]
g = (n for n in data)
data = [9]
print(list(g))
