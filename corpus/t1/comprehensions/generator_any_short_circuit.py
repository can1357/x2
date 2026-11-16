# tier: 1
# features: comprehensions, generator_expression
# expect: stdout
def mark(x):
    print('visit', x)
    return x
print(any(mark(x) for x in [0, 2, 3]))
