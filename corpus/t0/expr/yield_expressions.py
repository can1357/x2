def generator():
    a = yield
    b = yield value
    c = (yield value) + 1
    d = func((yield value))
    yield a, b, c, d
