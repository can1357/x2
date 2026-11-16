value = 1
def f():
    consume(value)
    del value
    return value
