# tier: 2
# features: dunders
# expect: stdout
class C:
    def __init__(self, x): self.x = x
    def __hash__(self): return 7
    def __eq__(self, other): return isinstance(other, C) and self.x == other.x
a = C(3); b = C(3); d = {a: 'first'}; d[b] = 'second'
print(len(d), d[a], hash(a) == hash(b))
