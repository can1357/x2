# tier: 1
# features: closures, closure, defaults
# expect: stdout
def outer():
    return [lambda i=i: i for i in range(3)]
print([f() for f in outer()])
