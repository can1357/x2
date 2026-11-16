value = 1
def outer():
    def middle():
        def inner():
            global value
            value += 1
        return inner
    return middle
