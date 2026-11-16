# tier: 1
# features: closures, closure, nonlocal
# expect: stdout
def outer():
    values = []
    def add(x):
        nonlocal values
        values += [x]
        return values[:]
    return add
f = outer()
print(f(1), f(2))
