def f(items):
    yield
    received = yield 1
    yield (received, 2)
    yield from items
    return 3
