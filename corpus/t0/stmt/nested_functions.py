def outer(value):
    def middle():
        def inner():
            return value
        return inner
    return middle
