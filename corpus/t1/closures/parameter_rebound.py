# tier: 1
# features: closures, closure
# expect: stdout
def outer(x):
    def get():
        return x
    x += 2
    return get
print(outer(3)())
