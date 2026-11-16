def outer():
    value = 1
    def inner():
        consume(value)
        nonlocal value
