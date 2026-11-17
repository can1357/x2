# tier: 2
# features: dunders, reversed, len
# expect: stdout
class Seq:
    def __len__(self):
        return 3
    def __getitem__(self, i):
        if not 0 <= i < 3:
            raise IndexError(i)
        return i * 10

print(list(reversed(Seq())))
class Rev(Seq):
    def __reversed__(self):
        return iter("cba")
print(list(reversed(Rev())))
class NoLen:
    def __getitem__(self, i):
        return i
try:
    reversed(NoLen())
except TypeError as error:
    print("TypeError:", error)
class NoneReversed(Seq):
    __reversed__ = None
try:
    reversed(NoneReversed())
except TypeError as error:
    print("TypeError:", error)
