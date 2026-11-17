# tier: 2
# features: dunders, generics
# expect: stdout
class Box:
    def __class_getitem__(cls, item):
        return f"Box[{item.__name__ if isinstance(item, type) else item}]"
print(Box[int], Box["x"])
class Fake:
    def __mro_entries__(self, bases):
        return (dict,)
class D(Fake()):
    pass
print(D.__mro__[1].__name__, D.__orig_bases__[0].__class__.__name__)
print(list[int], dict[str, list[int]], type(list[int]).__name__)
try:
    int[str]
except TypeError as error:
    print("TypeError:", error)
