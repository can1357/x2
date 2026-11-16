# tier: 4
# features: iterators
# expect: stdout
class I:
    def __init__(self): self.n = 0
    def __iter__(self): return self
    def __next__(self):
        self.n += 1
        if self.n == 1: raise ValueError
        if self.n == 3: raise StopIteration
        return self.n
x = I()
try: next(x)
except Exception as e: print(type(e).__name__)
print(next(x), next(x, 'done'))
