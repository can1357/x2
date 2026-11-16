# tier: 2
# features: dunders
# expect: stdout
class C:
    def __iadd__(self, other): print('iadd'); return NotImplemented
    def __add__(self, other): return other + 10
c = C(); c += 4; print(c, type(c).__name__)
