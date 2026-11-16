# tier: 1
# features: comprehensions, generator_expression
# expect: stdout
def source():
    print('source')
    return [1, 2]
g = (x * 2 for x in source())
print('created')
print(list(g))
print(list(g))
