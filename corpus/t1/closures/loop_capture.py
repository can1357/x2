# tier: 1
# features: closures, closure, lambda
# expect: stdout
def outer():
    fs = []
    for i in range(3):
        fs.append(lambda: i)
    return fs
print([f() for f in outer()])
