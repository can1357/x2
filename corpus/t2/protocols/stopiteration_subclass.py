# tier: 2
# features: dunders, iterators, stopiteration
# expect: stdout
class Done(StopIteration):
    pass

class Gen:
    def __init__(self):
        self.k = 0
    def __iter__(self):
        return self
    def __next__(self):
        self.k += 1
        if self.k > 2:
            raise Done("finished", self.k)
        return self.k

print(list(Gen()))
for v in Gen():
    print("v", v)
g = Gen()
next(g); next(g)
try:
    next(g)
except StopIteration as error:
    print(type(error).__name__, error.args, error.value)
print(sum(Gen()), max(Gen()), tuple(Gen()))
