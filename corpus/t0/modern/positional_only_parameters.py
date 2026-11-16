def call(a, b=1, /, c=2, *, d, **kwargs):
    return a, b, c, d, kwargs
class Callable:
    def __call__(self, /, value):
        return value
