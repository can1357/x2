# tier: 1
# features: closures, closure, nonlocal
# expect: stdout
def outer():
    x = 0
    def get():
        return x
    def put(value):
        nonlocal x
        x = value
    return get, put
get, put = outer()
print(get())
put(12)
print(get())
