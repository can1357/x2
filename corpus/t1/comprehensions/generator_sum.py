# tier: 1
# features: comprehensions, generator_expression
# expect: stdout
print(sum(x * x for x in range(5) if x % 2))
