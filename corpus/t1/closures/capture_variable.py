# tier: 1
# features: closures, closure
# expect: stdout
def outer():
    x = 1
    def get():
        return x
    print(get())
    x = 8
    return get
print(outer()())
