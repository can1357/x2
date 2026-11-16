# tier: 2
# features: basics
# expect: stdout
class C:
    def __init__(self, x, *, y=3): self.x = x; self.y = y
c = C(2, y=5)
print(c.x, c.y)
