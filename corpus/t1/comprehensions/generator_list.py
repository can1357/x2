# tier: 1
# features: comprehensions, generator_expression
# expect: stdout
print(list((i, j) for i in range(3) for j in range(i)))
