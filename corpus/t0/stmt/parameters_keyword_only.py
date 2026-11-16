def f(*, a, b=1):
    return a, b
def g(x, *, y, z=None):
    return x, y, z
def h(*args, required):
    return args, required
