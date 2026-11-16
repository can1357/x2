# tier: 2
# features: dunders
# expect: stdout
class C:
    def __eq__(self, other): return NotImplemented
c = C(); print(c == c, c == C(), c != C())
