# tier: 1
# features: closures, closure, nonlocal
# expect: stdout
def counter(start):
    def step():
        nonlocal start
        start += 1
        return start
    return step
a = counter(0)
b = counter(10)
print(a(), a(), b(), a(), b())
