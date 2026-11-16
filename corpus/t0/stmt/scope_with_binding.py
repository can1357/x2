def f(manager):
    with manager as (first, second):
        callback = lambda: first
    return first, second, callback
pass
