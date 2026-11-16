# tier: 4
# features: yield_from
# expect: stdout
class I:
    def __iter__(self): return self
    def __next__(self): return 3
    def close(self): print('custom close')
def g():
    yield from I()
x = g()
print(next(x))
x.close()
