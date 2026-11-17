# tier: 2
# features: super, dunders
# expect: stdout
class V:
    def __init__(self, x):
        self.x = x
    def __add__(self, other):
        return V(self.x + other.x)
    def __repr__(self):
        return f"V({self.x})"
    def __eq__(self, other):
        return isinstance(other, V) and self.x == other.x
    __hash__ = None

class Logged(V):
    def __add__(self, other):
        print("Logged add")
        return super().__add__(other)
    def __repr__(self):
        return "Logged:" + super().__repr__()

print(Logged(1) + V(2))
print(repr(Logged(5)))
print(super(Logged, Logged(1)).__eq__(V(1)))
print(Logged(3) == V(3))
