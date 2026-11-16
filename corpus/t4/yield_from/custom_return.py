# tier: 4
# features: yield_from
# expect: stdout
class I:
    def __iter__(self): return self
    def __next__(self): raise StopIteration('value')
def g():
    yield (yield from I())
print(list(g()))
