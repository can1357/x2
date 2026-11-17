# tier: 2
# features: dunders, inplace, operators
# expect: stdout
class Acc:
    def __init__(self, v):
        self.v = v
    def __add__(self, other):
        print("add")
        return Acc(self.v + other)
    def __repr__(self):
        return f"Acc({self.v})"

class InPlace(Acc):
    def __iadd__(self, other):
        print("iadd")
        self.v += other
        return self
    def __imul__(self, other):
        return NotImplemented

a = Acc(1)
b = a
a += 2
print(a, b, a is b)
c = InPlace(1)
d = c
c += 2
print(c, d, c is d)
try:
    c *= 3
except TypeError as error:
    print("TypeError:", error)
lst = [1]
alias = lst
lst += (2, 3)
print(lst, alias is lst)
