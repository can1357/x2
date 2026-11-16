# tier: 1
# features: closures, closure, recursion
# expect: stdout
def outer():
    def f(n):
        return 1 if n == 0 else n * f(n - 1)
    return f
print(outer()(5))
