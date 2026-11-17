# tier: 2
# features: dunders, len, bool
# expect: stdout
class L:
    def __init__(self, n):
        self.n = n
    def __len__(self):
        print("len called")
        return self.n

for n in [0, 3]:
    print("while" if L(n) else "skip")
    print(not L(n))

for bad in [-1, 2**70, 1.5, "x"]:
    try:
        if L(bad):
            pass
    except (TypeError, ValueError, OverflowError) as error:
        print(type(error).__name__ + ":", error)

class Both(L):
    def __bool__(self):
        print("bool wins")
        return True

print(bool(Both(0)))
