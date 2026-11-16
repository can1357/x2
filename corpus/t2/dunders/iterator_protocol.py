# tier: 2
# features: dunders
# expect: stdout
class C:
    def __init__(self): self.n = 0
    def __iter__(self): return self
    def __next__(self):
        self.n += 1
        if self.n > 2: raise StopIteration
        return self.n
c = C(); print(iter(c) is c, list(c), list(c))
