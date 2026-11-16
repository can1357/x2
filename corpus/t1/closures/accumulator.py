# tier: 1
# features: closures, closure, nonlocal
# expect: stdout
def make():
    total = 0
    def add(x):
        nonlocal total
        total += x
        return total
    return add
add = make()
print(add(3), add(-5), add(0), add(2**70))
