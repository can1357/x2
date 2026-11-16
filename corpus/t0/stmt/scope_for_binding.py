def f(items):
    for first, *rest in items:
        callback = lambda: rest
    return first, rest, callback
pass
