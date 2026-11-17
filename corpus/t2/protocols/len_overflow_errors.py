# tier: 2
# features: dunders, len, errors
# expect: stdout
class L:
    def __init__(self, v):
        self.v = v
    def __len__(self):
        return self.v

for v in [0, 5, -1, 2**63, True, 3.0, "4"]:
    try:
        print(repr(v), len(L(v)))
    except (ValueError, OverflowError, TypeError) as error:
        print(repr(v), type(error).__name__ + ":", error)
class Idx:
    def __index__(self):
        return 7
class L2:
    def __len__(self):
        return Idx()
print(len(L2()))
