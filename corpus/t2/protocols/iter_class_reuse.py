# tier: 2
# features: dunders, iterators
# expect: stdout
class Counter:
    def __init__(self, n):
        self.n = n
        self.i = 0
    def __iter__(self):
        return self
    def __next__(self):
        if self.i >= self.n:
            raise StopIteration
        self.i += 1
        return self.i

c = Counter(3)
print(list(c), list(c))
c.i = 1
print(list(c))
for x in Counter(2):
    for y in Counter(2):
        print(x, y)
it = Counter(2)
print(next(it), next(it), next(it, "done"))
