# tier: 2
# features: dunders, divmod, reflected
# expect: stdout
class Num:
    def __init__(self, v):
        self.v = v
    def __divmod__(self, other):
        return ("divmod", self.v, other)
    def __rdivmod__(self, other):
        return ("rdivmod", other, self.v)
    def __floordiv__(self, other):
        return NotImplemented
    def __rfloordiv__(self, other):
        return "rfloordiv"
print(divmod(Num(7), 2), divmod(2, Num(7)))
try:
    Num(1) // Num(2)
except TypeError as error:
    print("TypeError:", error)
print(5 // Num(1))
try:
    divmod(Num(1), Num(2)) and divmod(object(), Num(1))
except TypeError as error:
    print("TypeError:", error)
