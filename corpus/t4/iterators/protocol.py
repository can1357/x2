# tier: 4
# features: iterators
# expect: stdout
class I:
    def __init__(self): self.n = 0
    def __iter__(self): return self
    def __next__(self):
        self.n += 1
        if self.n > 2: raise StopIteration
        return self.n
x = I()
print(iter(x) is x)
print(list(x), list(x))
