value = 1
def f(value, /, *, other=2):
    return lambda: value + other
class C:
    def method(self, value):
        return value
