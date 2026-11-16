# tier: 4
# features: yield_from
# expect: stdout
class I:
    def __iter__(self): return self
    def __next__(self): return 1
    def throw(self, exc):
        print(type(exc).__name__)
        return 7
def g():
    yield from I()
x = g()
print(next(x))
print(x.throw(ValueError('x')))
x.close()
