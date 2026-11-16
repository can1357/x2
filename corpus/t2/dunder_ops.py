# tier: 2
# features: dunders, operators, notimplemented
# expect: stdout
class V:
    def __init__(self, x):
        self.x = x

    def __repr__(self):
        return f"V({self.x})"

    def __add__(self, other):
        if isinstance(other, V):
            return V(self.x + other.x)
        if isinstance(other, int):
            return V(self.x + other)
        return NotImplemented

    def __radd__(self, other):
        print("radd")
        return self + other

    def __eq__(self, other):
        print("eq", self, other)
        return isinstance(other, V) and self.x == other.x

    def __lt__(self, other):
        return self.x < other.x

    def __bool__(self):
        return self.x != 0

    def __len__(self):
        return abs(self.x)


print(V(1) + V(2), V(1) + 5, 5 + V(1), sum([V(1), V(2)], V(0)))
print(V(1) == V(1), V(1) != V(2), V(1) == 1)
print(sorted([V(3), V(1), V(2)]), V(1) > V(0), max(V(4), V(9)))
print(bool(V(0)), bool(V(-2)), len(V(-3)), "yes" if V(7) else "no")
try:
    V(1) + "s"
except TypeError as e:
    print("TypeError:", e)
try:
    V(1) <= V(2)
except TypeError as e:
    print("TypeError:", e)
