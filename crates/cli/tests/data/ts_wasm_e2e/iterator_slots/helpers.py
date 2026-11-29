def step(iterator):
    return next(iterator)
def numbers():
    yield 7
    yield 8
class Counter:
    def __init__(self):
        self.n = 0
    def __iter__(self):
        return self
    def __next__(self):
        self.n += 1
        if self.n > 2:
            raise StopIteration
        return self.n
    @property
    def next(self):
        raise AssertionError("JS next consulted on Python iterator")
