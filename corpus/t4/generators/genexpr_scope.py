# tier: 4
# features: generators, genexpr
# expect: stdout
n = 'outer'
print(list(n for n in range(2)))
print(n)
