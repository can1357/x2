# tier: 1
# features: closures, closure, del
# expect: stdout
def outer():
    x = 3
    def get():
        return x
    del x
    return get
try:
    outer()()
except NameError as e:
    print(type(e).__name__)
