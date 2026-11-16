def generator():
    a = yield from source
    b = (yield from other)
    c = func((yield from third))
    yield from (x for x in source)
    return a, b, c
