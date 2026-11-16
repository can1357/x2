# tier: 1
# features: comprehensions, evaluation_order
# expect: stdout
def mark(label, x):
    print(label, x)
    return x
print([mark('value', x) for x in range(4) if mark('first', x) if mark('second', x % 2)])
