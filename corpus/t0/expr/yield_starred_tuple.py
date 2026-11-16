def generator():
    yield *first, middle, *last
    a = yield *first,
    b = (yield (*first, *last))
    yield a, b
