# tier: 2
# features: dunders, bool, len
# expect: stdout
class Neither:
    pass
class LenNone:
    __len__ = None
class BoolNone:
    __bool__ = None
    def __len__(self):
        return 0
print(bool(Neither()))
for cls in [LenNone, BoolNone]:
    try:
        bool(cls())
    except TypeError as error:
        print(cls.__name__, "TypeError:", error)
class Raises:
    def __bool__(self):
        raise ValueError("no truth")
try:
    if Raises():
        pass
except ValueError as error:
    print("ValueError:", error)
try:
    print(Raises() or "unreachable")
except ValueError as error:
    print("short-circuit still evaluates:", error)
