# tier: 4
# features: generators, genexpr
# expect: stdout
data = [1]
g = ((i, j) for i in range(2) for j in data)
data = [7, 8]
print(list(g))
