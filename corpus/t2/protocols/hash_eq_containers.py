# tier: 2
# features: dunders, hash, dict
# expect: stdout
class Key:
    def __init__(self, k):
        self.k = k
    def __hash__(self):
        print("hash", self.k)
        return self.k % 3
    def __eq__(self, other):
        print("eq", self.k, other.k)
        return self.k == other.k

d = {}
d[Key(1)] = "a"
d[Key(4)] = "b"
print(len(d))
print(d[Key(4)])
print(Key(7) in d)

class BadHash:
    def __hash__(self):
        return "nope"
try:
    {BadHash(): 1}
except TypeError as error:
    print("TypeError:", error)
