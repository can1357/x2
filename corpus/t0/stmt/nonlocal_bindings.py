def outer():
    x = y = 0
    def inner():
        nonlocal x, y
        x += 1
        y = x
    return inner
