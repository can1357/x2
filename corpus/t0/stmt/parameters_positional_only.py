def f(a, b, /):
    return a, b
def g(a, /, b):
    return a, b
def h(a=1, /, b=2):
    return a + b
