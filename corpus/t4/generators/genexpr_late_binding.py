# tier: 4
# features: generators, genexpr
# expect: stdout
x = 10
g = (x + n for n in range(2))
x = 20
print(list(g))
print(x)
