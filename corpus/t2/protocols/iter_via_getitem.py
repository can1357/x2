# tier: 2
# features: dunders, iterators, getitem
# expect: stdout
class Squares:
    def __getitem__(self, i):
        if i >= 4:
            raise IndexError
        return i * i

print(list(Squares()), 9 in Squares(), sorted(Squares(), reverse=True))
it = iter(Squares())
print(next(it), next(it), type(it).__name__)
class StopEarly:
    def __getitem__(self, i):
        if i == 2:
            raise StopIteration
        return i
print(list(StopEarly()))
class KeyErr:
    def __getitem__(self, i):
        raise KeyError(i)
try:
    list(KeyErr())
except KeyError as error:
    print("KeyError:", error)
