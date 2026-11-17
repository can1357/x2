# tier: 2
# features: dunders, index
# expect: stdout
class Idx:
    def __init__(self, v):
        self.v = v
    def __index__(self):
        print("index", self.v)
        return self.v

data = list(range(10))
print(data[Idx(3)], data[Idx(-1)], data[Idx(1):Idx(4)])
print("abcdef"[Idx(2)], range(Idx(5))[Idx(2)], bin(Idx(5)), hex(Idx(255)))
print([0] * Idx(3), bytes(Idx(2)))
class BadIdx:
    def __index__(self):
        return 1.5
try:
    data[BadIdx()]
except TypeError as error:
    print("TypeError:", error)
try:
    data[1.0]
except TypeError as error:
    print("TypeError:", error)
