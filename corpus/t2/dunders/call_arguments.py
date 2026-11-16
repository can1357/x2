# tier: 2
# features: dunders
# expect: stdout
class C:
    def __call__(self, x, *, y=2): return x + y
c = C(); print(callable(c), c(3, y=4))
