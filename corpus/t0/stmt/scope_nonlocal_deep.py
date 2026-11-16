def outer():
    value = 1
    def middle():
        def inner():
            nonlocal value
            value += 1
        return inner
    return middle
