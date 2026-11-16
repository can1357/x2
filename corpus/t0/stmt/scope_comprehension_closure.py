def f(items):
    callbacks = [lambda: item for item in items]
    nested = [[lambda: (x, y) for y in items] for x in items]
    return callbacks, nested
pass
