# tier: 2
# features: dunders, comparisons, reflected
# expect: stdout
class A:
    def __init__(self, v):
        self.v = v
    def __lt__(self, other):
        print("A.__lt__")
        return NotImplemented
    def __eq__(self, other):
        print("A.__eq__")
        return NotImplemented

class B:
    def __init__(self, v):
        self.v = v
    def __gt__(self, other):
        print("B.__gt__")
        return self.v > other.v

a, b = A(1), B(2)
if a < b:
    print("a < b")
print(a == b)
print(a != b)
try:
    a > b
except TypeError as error:
    print("TypeError:", error)
x = A(1)
print(x == x)
