# tier: 2
# features: dunders, contains
# expect: stdout
class Box:
    def __init__(self, items):
        self.items = items
    def __contains__(self, item):
        print("contains", item)
        return item in self.items

class OnlyIter:
    def __iter__(self):
        print("iter")
        return iter([1, 2, 3])

class OnlyGetitem:
    def __getitem__(self, i):
        if i > 2:
            raise IndexError(i)
        return i * 2

class ReturnsList:
    def __contains__(self, item):
        return [1]

print(2 in Box([1, 2]), 5 not in Box([1]))
print(3 in OnlyIter(), 9 in OnlyIter())
print(4 in OnlyGetitem(), 5 in OnlyGetitem())
print(1 in ReturnsList())
try:
    1 in object()
except TypeError as error:
    print("TypeError:", error)
