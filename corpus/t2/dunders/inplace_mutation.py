# tier: 2
# features: dunders
# expect: stdout
class C:
    def __init__(self): self.x = 0
    def __iadd__(self, other): self.x += other; return self
c = C(); alias = c; c += 3
print(c is alias, alias.x)
