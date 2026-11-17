# tier: 2
# features: dunders, iterators, errors
# expect: stdout
class BadIter:
    def __iter__(self):
        return [1, 2]

class NoneIter:
    __iter__ = None
    def __getitem__(self, i):
        return i

class NextOnly:
    def __next__(self):
        return 1

for obj in [BadIter(), NoneIter(), NextOnly(), 5]:
    try:
        for x in obj:
            print(x)
            break
    except TypeError as error:
        print("TypeError:", error)
