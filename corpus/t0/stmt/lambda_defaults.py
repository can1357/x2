def f(callback=lambda x, /: x + 1):
    return callback
def g(callback=lambda *, x=1: x):
    return callback()
pass
