# tier: 2
# features: dunders, comparisons
# expect: stdout
class OnlyEq:
    def __init__(self, v):
        self.v = v
    def __eq__(self, other):
        print("eq")
        return self.v == getattr(other, "v", None)

class EqReturnsObj:
    def __eq__(self, other):
        return "truthy-string"

a, b = OnlyEq(1), OnlyEq(1)
print(a != b)
print(a != OnlyEq(2))
print(EqReturnsObj() == 1, EqReturnsObj() != 1)
print(OnlyEq.__hash__ is None)
try:
    {OnlyEq(1)}
except TypeError as error:
    print("TypeError:", error)
print([OnlyEq(1)].count(OnlyEq(1)), OnlyEq(1) in [1, OnlyEq(1)])
