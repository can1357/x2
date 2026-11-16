def outer():
    value = 1
    class C:
        nonlocal value
        value += 1
        def method(self):
            return value
    return C
