# tier: 1
# features: comprehensions, dict, evaluation_order
# expect: stdout
def mark(x):
    print(x)
    return x
print({mark(i): mark(i + 10) for i in range(2)})
