def outer():
    value = 1
    class C:
        value = 2
        def method(self):
            def inner():
                return value
            return inner
    return C
