def outer(value):
    callback = lambda extra=1: value + extra
    value = 2
    return callback
pass
